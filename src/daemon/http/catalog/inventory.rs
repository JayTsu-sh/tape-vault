//! Inventory reads join cached physical observations and current FDB ownership.
//! No query in this module opens a device or queues an executor request.
use super::*;
use sha2::{Digest, Sha256};
use uuid::Uuid;

type LegacyCursor = (u8, BTreeMap<String, String>, String, String);
type Cursor = (u8, [u8; 32], String, String);

fn scope_digest(scopes: &BTreeMap<String, String>) -> [u8; 32] {
    Sha256::digest(serde_json::to_vec(scopes).expect("库范围可以编码")).into()
}

fn decode_cursor(
    encoded: &str,
    scopes: &BTreeMap<String, String>,
    digest: [u8; 32],
) -> Option<(String, String)> {
    let bytes = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    if let Ok((2, bound, library, barcode)) = serde_json::from_slice::<Cursor>(&bytes)
        && bound == digest
        && scopes.contains_key(&library)
    {
        return Some((library, barcode));
    }
    let (1, bound, library, barcode) = serde_json::from_slice::<LegacyCursor>(&bytes).ok()? else {
        return None;
    };
    (bound == *scopes && scopes.contains_key(&library)).then_some((library, barcode))
}

pub(super) struct InventorySnapshot {
    pub(super) status: crate::daemon::node::RaftNodeStatus,
    pub(super) observation: Value,
    drive_ha: bool,
}

pub(super) async fn snapshot(
    ctx: &Context,
    serial: &str,
    route: ActiveLibraryRoute,
) -> Result<InventorySnapshot, CatalogError> {
    let view = ctx
        .catalog
        .active_library_management_view(serial, route)
        .await?;
    Ok(snapshot_from_view(ctx, serial, &view))
}

pub(super) fn snapshot_from_view(ctx: &Context, serial: &str, view: &Value) -> InventorySnapshot {
    let changer = ctx.owner.as_ref().and_then(|_| ctx.changer(serial));
    let mut status = changer
        .as_ref()
        .map(|status| status.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .unwrap_or_default();
    let drive_ha = view["drive_level_ha"] == true;
    let mut management = (*status.management).clone();
    for field in ["inventory", "monitor"] {
        management[field] = view[field].clone();
    }
    status.management = Arc::new(management);
    let mut observation = crate::daemon::management::inventory_observation(&status);
    if drive_ha && !view["inventory"].is_null() {
        let current = view["inventory_owner_current"] == true
            && !status.shutting_down
            && !status.catalog_pending
            && status.executor_ready
            && status.executor.as_ref().is_some_and(|owner| {
                owner.fenced
                    && observation["owner"] == owner.node
                    && observation["round"] == owner.round
            });
        observation["owner_matches_current"] = json!(current);
    }
    InventorySnapshot {
        status,
        observation,
        drive_ha,
    }
}

fn tape_view(serial: &str, snapshot: &InventorySnapshot, data: Value) -> Value {
    let s = &snapshot.status;
    let barcode = data["barcode"].as_str().expect("catalog inventory barcode");
    let inventory = &s.management["inventory"];
    let locations: Vec<_> = inventory["volumes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v["barcode"] == barcode)
        .collect();
    let location = (locations.len() == 1).then(|| locations[0]);
    let cleaning = crate::changer::element::cleaning_source(
        location
            .and_then(|l| l["medium_type"].as_u64())
            .and_then(|v| v.try_into().ok()),
        Some(barcode),
    );
    let assignment = &data["assignment"];
    let monitor = &data["monitor"];
    let sample = &monitor["sample"];
    let observation = &snapshot.observation;
    let state = crate::managed_catalog::tape_inventory_state(
        &data,
        inventory,
        observation["owner_matches_current"] == true,
    );
    let alerts = sample["alerts"].as_array();
    let status = match state {
        "duplicated" | "missing" | "require_validate" => "error",
        "require_replace" => "degraded",
        "blacklisted" => "warning",
        "unknown" => "unknown",
        "appendable" if sample["errors"].as_array().is_some_and(|v| v.is_empty()) => {
            if alerts.is_some_and(|a| !a.is_empty()) {
                "warning"
            } else {
                "ok"
            }
        }
        _ => "info",
    };
    let maximum = sample["data"]["maximum"].as_u64();
    let remaining = sample["data"]["remaining"].as_u64();
    json!({
        "tapeid":barcode,"barcode":barcode,"library":serial,"library_serial":serial,
        "pool_id":data["pool"]["id"],"poolname":data["pool"]["name"],
        "pool_name":data["pool"]["name"],"volume_uuid":assignment["volume"],
        "status":status,
        "state":state,"cleaning":cleaning.is_some(),"cleaning_source":cleaning,
        "online":assignment["online"],"blacklisted":assignment["blacklisted"],
        "offline":assignment["online"].as_bool().map(|v|!v),
        "offline_message":assignment["offline_message"],
        "usable":maximum,"used":maximum.zip(remaining).and_then(|(m,r)|m.checked_sub(r)),"available":remaining,
        "reclaimable":data["statistics"]["reclaimable"],"reclaimable_unit":"percent",
        "reclaimable_bytes":data["statistics"]["reclaimable_bytes"],"live_bytes":data["statistics"]["live_bytes"],
        "live_data_objects":data["statistics"]["live_data_objects"],"statistics":data["statistics"],
        "capacity_unit":"bytes","capacity_source":if maximum.is_some(){"mam"}else{"unknown"},
        "monitor":monitor,"library_monitor":s.management["monitor"],
        "location":location.and_then(|l|match l["element_type"].as_u64(){Some(1)=>Some("robot"),Some(2)=>Some("homeslot"),Some(3)=>Some("ieslot"),Some(4)=>Some("drive"),_=>None}),
        "address":location.and_then(|l|l["address"].as_u64()),
        "inventory_observation":observation,"task_id":data["task_id"],
        "task_progress":data["task_progress"],"assignment":assignment
    })
}

pub(super) async fn enrich_tape(
    ctx: &Context,
    serial: &str,
    route: ActiveLibraryRoute,
    status: &InventorySnapshot,
    row: &mut Value,
) -> Result<(), CatalogError> {
    if status.drive_ha && row["observation"].is_object() {
        let sample = &row["observation"];
        let current = sample["owner_current"] == true
            && status.observation["owner_matches_current"] == true
            && status.observation["owner"] == sample["node"]
            && status.observation["round"] == sample["round"]
            && status.observation["observed_at"] == sample["observed_at"];
        row["observation"]["owner_current"] = json!(current);
    }
    let presentation = tape_with_statistics(ctx, serial, route, status, row.clone()).await?;
    row["location_kind"] = presentation["location"].clone();
    for (key, value) in presentation.as_object().expect("tape view") {
        if !row.as_object().expect("tape row").contains_key(key) {
            row[key] = value.clone();
        }
    }
    Ok(())
}
pub(super) async fn tape_with_statistics(
    ctx: &Context,
    serial: &str,
    route: ActiveLibraryRoute,
    status: &InventorySnapshot,
    mut row: Value,
) -> Result<Value, CatalogError> {
    let barcode = row["barcode"]
        .as_str()
        .expect("validated inventory barcode")
        .to_owned();
    row["statistics"] = ctx
        .catalog
        .active_tape_statistics(serial, route, &barcode)
        .await?;
    Ok(tape_view(serial, status, row))
}

fn selected(
    routes: &BTreeMap<String, ActiveLibraryRoute>,
    serial: Option<String>,
) -> Result<Vec<String>, Box<Response>> {
    match serial {
        Some(serial) if routes.contains_key(&serial) => Ok(vec![serial]),
        Some(_) => Err(Box::new(reply(
            StatusCode::NOT_FOUND,
            json!({"error":"带库未配置"}),
        ))),
        None => Ok(routes.keys().cloned().collect()),
    }
}

async fn list(ctx: Arc<Context>, serial: Option<String>, request: Request) -> Response {
    let _permit = match pools::budget(&ctx) {
        Ok(v) => v,
        Err(e) => return *e,
    };
    let routes = match ctx.catalog_routes().await {
        Ok(routes) => routes,
        Err(error) => return catalog_error(error),
    };
    let names = match selected(&routes, serial) {
        Ok(v) => v,
        Err(e) => return *e,
    };
    let limit = match query_value(&request, "limit") {
        Ok(None) => 100,
        Ok(Some(s)) => match s.parse::<usize>() {
            Ok(n) if (1..=100).contains(&n) => n,
            _ => return invalid("磁带分页须在 1..=100"),
        },
        Err(e) => return invalid(e),
    };
    let scopes: BTreeMap<_, _> = names
        .iter()
        .map(|s| (s.clone(), routes[s].route.namespace.to_string()))
        .collect();
    let digest = scope_digest(&scopes);
    let cursor = match query_value(&request, "after") {
        Ok(None) => None,
        Ok(Some(s)) if s.len() <= 16384 => match decode_cursor(s, &scopes, digest) {
            Some(cursor) => Some(cursor),
            None => return invalid("磁带游标不属于当前带库或 namespace"),
        },
        _ => return invalid("磁带分页游标无效"),
    };
    let mut rows: Vec<Value> = Vec::new();
    let mut availability = BTreeMap::new();
    let mut next = None;
    for serial in names {
        if cursor.as_ref().is_some_and(|(last, _)| serial < *last) {
            continue;
        }
        let after = cursor
            .as_ref()
            .filter(|(last, _)| *last == serial)
            .map(|(_, b)| b.as_str());
        let route = routes[&serial];
        let status = match snapshot(&ctx, &serial, route).await {
            Ok(v) => v,
            Err(e) => return catalog_error(e),
        };
        let remaining = limit - rows.len();
        let mut page = match ctx
            .catalog
            .active_tape_page_for_route(&serial, route, None, after, remaining.max(1))
            .await
        {
            Ok(page) => page,
            Err(error) => return catalog_error(error),
        };
        availability.insert(serial.clone(), page["inventory_available"].clone());
        if remaining == 0 {
            if !page["items"].as_array().expect("tape page").is_empty() {
                let last = rows.last().expect("nonempty page");
                next = Some((
                    last["library_serial"].as_str().unwrap().to_owned(),
                    last["barcode"].as_str().unwrap().to_owned(),
                ));
                break;
            }
            continue;
        }
        for mut row in page["items"].as_array_mut().expect("tape page").drain(..) {
            if let Err(error) = enrich_tape(&ctx, &serial, route, &status, &mut row).await {
                return catalog_error(error);
            }
            rows.push(row);
        }
        if let Some(after) = page["next"].as_str() {
            next = Some((serial, after.to_owned()));
            break;
        }
    }
    let next = next
        .map(|(s, b)| URL_SAFE_NO_PAD.encode(serde_json::to_vec(&(2u8, digest, s, b)).unwrap()));
    reply(
        StatusCode::OK,
        json!({"version":1,"items":rows,"limit":limit,"next":next,"inventory_available":availability}),
    )
}

pub(super) async fn tapes(State(ctx): State<Arc<Context>>, request: Request) -> Response {
    list(ctx, None, request).await
}

fn one(ctx: &Context, serial: Option<String>) -> Result<String, Box<Response>> {
    let routes = ctx.routes_snapshot();
    let names = selected(&routes, serial)?;
    if names.len() != 1 {
        return Err(Box::new(invalid("多个带库时必须指定 --library 或库路径")));
    }
    Ok(names[0].clone())
}

async fn import(
    ctx: Arc<Context>,
    serial: Option<String>,
    barcode: String,
    pool: Uuid,
    request: Request,
) -> Response {
    let serial = match one(&ctx, serial) {
        Ok(s) => s,
        Err(e) => return *e,
    };
    let (parts, body) = request.into_parts();
    let prepared = match management::body(Request::new(body)).await {
        Ok(r) => r,
        Err(e) => return e,
    };
    if prepared.value()["library"] != serial
        || prepared.value()["change"]["kind"] != "media-import"
        || prepared.value()["change"]["barcode"] != barcode
        || prepared.value()["change"]["pool"] != pool.to_string()
    {
        return invalid("导入请求与带库、条码或操作类型不符");
    }
    management::admit(
        State(ctx),
        Path(serial),
        Request::from_parts(parts, Body::from(prepared.value().to_string())),
    )
    .await
}

pub(super) async fn pool_scope(
    ctx: &Context,
    serial: &str,
    pool: &str,
) -> Result<Uuid, Box<Response>> {
    let Some(route) = ctx.route(serial) else {
        return Err(Box::new(reply(
            StatusCode::NOT_FOUND,
            json!({"error":"带库未配置"}),
        )));
    };
    let id = Uuid::parse_str(pool)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == pool)
        .ok_or_else(|| Box::new(invalid("池 UUID 无效或不规范")))?;
    match ctx.catalog.active_pool_for_route(serial, route, id).await {
        Ok(Some(_)) => Ok(id),
        Ok(None) => Err(Box::new(reply(
            StatusCode::NOT_FOUND,
            json!({"error":"池不属于指定带库或不存在"}),
        ))),
        Err(e) => Err(Box::new(catalog_error(e))),
    }
}

pub(super) async fn pool_import(
    State(ctx): State<Arc<Context>>,
    Path((serial, pool, barcode)): Path<(String, String, String)>,
    request: Request,
) -> Response {
    let pool = match pool_scope(&ctx, &serial, &pool).await {
        Ok(v) => v,
        Err(e) => return *e,
    };
    import(ctx, Some(serial), barcode, pool, request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_cursor_remains_small_and_rejects_namespace_changes() {
        let mut scopes: BTreeMap<_, _> = (0..256)
            .map(|n| (format!("LIB-{n:04}"), Uuid::new_v4().to_string()))
            .collect();
        let serial = "LIB-0001";
        let barcode = "TEST0001";
        let digest = scope_digest(&scopes);
        let cursor =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&(2u8, digest, serial, barcode)).unwrap());
        assert!(cursor.len() < 512);
        assert_eq!(
            decode_cursor(&cursor, &scopes, digest),
            Some((serial.into(), barcode.into()))
        );
        scopes.insert(serial.into(), Uuid::new_v4().to_string());
        assert!(decode_cursor(&cursor, &scopes, scope_digest(&scopes)).is_none());

        let scopes = BTreeMap::from([(serial.to_owned(), scopes[serial].clone())]);
        let legacy =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&(1u8, &scopes, serial, barcode)).unwrap());
        assert_eq!(
            decode_cursor(&legacy, &scopes, scope_digest(&scopes)),
            Some((serial.into(), barcode.into()))
        );
    }
}
