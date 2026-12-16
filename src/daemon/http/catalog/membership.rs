use super::*;
use crate::managed_catalog::membership::{Change, Device, Devices};
use crate::scsi::inquiry::{fc_target_port_in, parse_cached_unit_serial};
use uuid::Uuid;

fn fc_devices(root: &std::path::Path) -> std::io::Result<Devices> {
    let mut result = Devices::new();
    for entry in std::fs::read_dir(root.join("class/scsi_generic"))? {
        let sg = entry?.path();
        let device = sg.join("device");
        let read = |field| {
            std::fs::read_to_string(device.join(field))
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        if read("type") != "8" || read("state") != "running" {
            continue;
        }
        let Ok(Some(port)) = fc_target_port_in(root, &sg) else {
            continue;
        };
        let Some(serial) = std::fs::read(device.join("vpd_pg80"))
            .ok()
            .and_then(|b| parse_cached_unit_serial(&b))
        else {
            continue;
        };
        if serial.len() > 64
            || !serial
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            continue;
        }
        let model = read("model");
        let vendor = read("vendor");
        if model.is_empty() || vendor.is_empty() {
            continue;
        }
        let d = result.entry(serial).or_insert_with(|| Device {
            scsi_vendor_id: vendor.clone(),
            model: model.clone(),
            ports: Default::default(),
        });
        if d.model != model || d.scsi_vendor_id != vendor {
            return Err(std::io::Error::other("FC 带库身份冲突"));
        }
        d.ports.insert(port);
    }
    Ok(result)
}

// Only the drive-HA service reports cached Linux identities. GET never issues SCSI.
pub fn start_fc_observer(catalog: Arc<ManagedCatalog>, node: u64) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("ltfsd-fc".into())
        .spawn(move || {
            loop {
                let result = fc_devices(std::path::Path::new("/sys")).and_then(|devices| {
                    futures_executor::block_on(catalog.report_fc(node, &devices))
                        .map_err(std::io::Error::other)
                });
                if let Err(e) = result {
                    log::warn!("无法更新 FC 带库清单：{e}");
                }
                std::thread::sleep(std::time::Duration::from_secs(30));
            }
        })?;
    Ok(())
}

fn nodes(ctx: &Context) -> Vec<u64> {
    ctx.owner
        .iter()
        .flat_map(|o| o.peers.keys().copied())
        .collect()
}

pub(super) async fn guard(
    State(ctx): State<Arc<Context>>,
    Path(params): Path<HashMap<String, String>>,
    mut request: Request,
    next: axum::middleware::Next,
) -> Response {
    if request.uri().path().starts_with("/libraries/")
        && let Some(serial) = params.get("serial")
        && let Some(route) = ctx.routes.get(serial)
    {
        match ctx.catalog.require_managed_library(serial).await {
            Ok(Some(state)) => {
                if state
                    .namespace
                    .is_some_and(|ns| ns != route.route.namespace)
                {
                    return unavailable("带库目录已变更，请核对纳管记录");
                }
                request.extensions_mut().insert(state);
            }
            Ok(None) => {}
            Err(CatalogError::Invalid(_)) => {
                return reply(
                    StatusCode::NOT_FOUND,
                    json!({"error":"library_not_managed"}),
                );
            }
            Err(e) => return pools::failure(e),
        }
    }
    next.run(request).await
}

pub(super) fn decorate(row: &mut Value, state: Option<&Change>) {
    row["membership_revision"] = json!(state.map_or(Uuid::nil(), |s| s.operation));
    if let Some(name) = state.and_then(|s| s.name.as_ref()) {
        row["name"] = json!(name);
    }
}

pub(super) async fn list(ctx: &Context, filter: Option<&str>, available: bool) -> Response {
    let ids = if available { nodes(ctx) } else { vec![] };
    let (states, devices) = match ctx.catalog.memberships(&ids).await {
        Ok(v) => v,
        Err(e) => return pools::failure(e),
    };
    let mut items = Vec::new();
    let serials = ctx
        .routes
        .keys()
        .chain(states.keys())
        .chain(devices.keys())
        .collect::<std::collections::BTreeSet<_>>();
    for serial in serials {
        if filter.is_some_and(|f| f != serial) {
            continue;
        }
        let state = states.get(serial);
        let route = ctx.routes.get(serial);
        let managed = state.map_or(route.is_some(), |s| s.managed);
        if available == managed {
            continue;
        }
        let mut row = if let Some(route) = route {
            if state
                .and_then(|s| s.namespace)
                .is_some_and(|ns| ns != route.route.namespace)
            {
                return unavailable("带库目录已变更，请核对纳管记录");
            }
            match queries::library_view(ctx, serial, *route, false).await {
                Ok(v) => v,
                Err(e) => return pools::failure(e),
            }
        } else {
            let Some(device) = devices
                .get(serial)
                .or_else(|| state.filter(|s| s.managed)?.device.as_ref())
            else {
                continue;
            };
            json!({"library_serial":serial,"model":device.model,"scsi_vendor_id":device.scsi_vendor_id,
                "device":device,"registration_pending":true,"inventory_state":"uncollected"})
        };
        decorate(&mut row, state);
        items.push(row);
    }
    if filter.is_some() && items.is_empty() {
        return reply(StatusCode::NOT_FOUND, json!({"error":"library_not_found"}));
    }
    reply(StatusCode::OK, json!({"version":1,"items":items}))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    version: u8,
    operation: Uuid,
    library_serial: String,
    membership_revision: Uuid,
    name: Option<String>,
    device: Option<Device>,
}

pub(super) async fn add(State(ctx): State<Arc<Context>>, request: Request) -> Response {
    change(ctx, None, request).await
}
pub(super) async fn remove(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    change(ctx, Some(serial), request).await
}
async fn change(ctx: Arc<Context>, target: Option<String>, request: Request) -> Response {
    if ctx.owner.is_none() {
        return reply(StatusCode::METHOD_NOT_ALLOWED, json!({"error":"read_only"}));
    }
    let _permit = match pools::budget(&ctx) {
        Ok(p) => p,
        Err(e) => return *e,
    };
    if request.uri().query().is_some() || request.headers().contains_key("x-tapers-logical-library")
    {
        return invalid("物理带库操作不接受查询参数或逻辑库范围");
    }
    let headers = request.headers().clone();
    let body: Body = match pools::body_with_limit(request, 8192).await {
        Ok(v) => v,
        Err(e) => return *e,
    };
    if body.version != 1 || target.as_ref().is_some_and(|s| s != &body.library_serial) {
        return invalid("请求版本或目标带库不符");
    }
    let route = ctx.routes.get(&body.library_serial).copied();
    // The receipt binds the original request, even if a pending FC device
    // acquired a route after commit. The catalog checks live scope on first use.
    let mut values = headers.get_all("x-tapers-catalog-namespace").iter();
    let namespace = match (values.next(), values.next()) {
        (None, None) => None,
        (Some(value), None) => match value
            .to_str()
            .ok()
            .and_then(|s| pools::canonical_id(s).ok())
        {
            Some(ns) => Some(ns),
            None => return reply(StatusCode::CONFLICT, json!({"error":"namespace_changed"})),
        },
        _ => return reply(StatusCode::CONFLICT, json!({"error":"namespace_changed"})),
    };
    let change = Change {
        operation: body.operation,
        library_serial: body.library_serial,
        namespace,
        revision: body.membership_revision,
        managed: target.is_none(),
        name: body.name,
        device: body.device,
    };
    match ctx
        .catalog
        .change_membership(&change, route, &nodes(&ctx))
        .await
    {
        Ok(()) => reply(
            StatusCode::OK,
            json!({"version":1,"operation":change.operation,"library_serial":change.library_serial,"managed":change.managed,"registration_pending":change.managed && change.namespace.is_none()}),
        ),
        Err(e) => match e.domain() {
            CatalogError::PoolBusy | CatalogError::LibraryHandoffBusy(_) => reply(
                StatusCode::CONFLICT,
                json!({"error":"library_busy","detail":"仍有关联资源、未完成的任务或设备操作"}),
            ),
            CatalogError::IdempotencyMismatch => reply(
                StatusCode::CONFLICT,
                json!({"error":"membership_changed","detail":"设备、纳管状态或请求内容已变化，请刷新核对"}),
            ),
            _ => pools::failure(e),
        },
    }
}

#[test]
fn cached_fc_changers_merge_paths_and_ignore_drives_or_truncated_vpd() {
    let root = std::env::temp_dir().join(format!("membership-{}", Uuid::new_v4()));
    for (id, kind, serial) in [
        (1, "8", "LIB1"),
        (2, "8", "LIB1"),
        (3, "1", "DRV1"),
        (4, "8", "BAD"),
    ] {
        let port = format!("rport-2:0-{id}");
        let remote = root.join("class/fc_remote_ports").join(&port);
        let device = root.join("devices").join(port).join("target/2:0:0:1");
        let sg = root.join("class/scsi_generic").join(format!("sg{id}"));
        for path in [&remote, &device, &sg] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::os::unix::fs::symlink(&device, sg.join("device")).unwrap();
        std::fs::write(remote.join("port_name"), format!("0x500000000000000{id}")).unwrap();
        for (field, value) in [
            ("vendor", "IBM "),
            ("model", " TS4300"),
            ("type", kind),
            ("state", "running\n"),
        ] {
            std::fs::write(device.join(field), value).unwrap();
        }
        std::fs::write(
            device.join("vpd_pg80"),
            [&[8, 0x80, 0, 4], serial.as_bytes()].concat(),
        )
        .unwrap();
    }
    let rows = fc_devices(&root).unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows["LIB1"].ports.len(), 2);
    assert_eq!(rows["LIB1"].model, "TS4300");
}
