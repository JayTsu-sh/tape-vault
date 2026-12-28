//! Read operational facts from FDB; never dispatch a device request.
use super::*;
use uuid::Uuid;

pub(super) fn known_query(request: &Request, allowed: &[&str]) -> Result<(), Box<Response>> {
    for part in request
        .uri()
        .query()
        .unwrap_or("")
        .split('&')
        .filter(|s| !s.is_empty())
    {
        let (key, _) = part
            .split_once('=')
            .ok_or_else(|| Box::new(invalid("查询参数格式无效")))?;
        if !allowed.contains(&key) {
            return Err(Box::new(invalid("查询包含不支持的参数")));
        }
        query_value(request, key).map_err(|e| Box::new(invalid(e)))?;
    }
    Ok(())
}
pub(super) fn scoped(
    ctx: &Context,
    serial: &str,
    request: &Request,
    allowed: &[&str],
) -> Result<(OwnedSemaphorePermit, ActiveLibraryRoute), Box<Response>> {
    let permit = pools::budget(ctx)?;
    let route = pools::route(ctx, serial)?;
    pools::namespace(request.headers(), route)?;
    known_query(request, allowed)?;
    Ok((permit, route))
}
pub(super) async fn scoped_metadata(
    ctx: &Context,
    serial: &str,
) -> Result<(OwnedSemaphorePermit, ActiveLibraryRoute), Box<Response>> {
    metadata_with_permit(ctx, serial, pools::budget(ctx)?).await
}

pub(super) async fn scoped_metadata_write(
    ctx: &Context,
    serial: &str,
) -> Result<(OwnedSemaphorePermit, ActiveLibraryRoute), Box<Response>> {
    // Only this pre-body refusal is known not to have reached the catalog.
    let permit =
        pools::budget(ctx).map_err(|_| Box::new(nodes::writer_unavailable("管理并发已达上限")))?;
    metadata_with_permit(ctx, serial, permit).await
}

async fn metadata_with_permit(
    ctx: &Context,
    serial: &str,
    permit: OwnedSemaphorePermit,
) -> Result<(OwnedSemaphorePermit, ActiveLibraryRoute), Box<Response>> {
    let route = read_library_route(ctx, serial)
        .await
        .map_err(|error| Box::new(pools::failure(error)))?
        .ok_or_else(pools::library_not_found)?;
    Ok((permit, route))
}

pub(super) fn validate_metadata_request(
    request: &Request,
    allowed: &[&str],
    (permit, route): (OwnedSemaphorePermit, ActiveLibraryRoute),
) -> Result<(OwnedSemaphorePermit, ActiveLibraryRoute), Box<Response>> {
    pools::namespace(request.headers(), route)?;
    known_query(request, allowed)?;
    Ok((permit, route))
}

fn age(time: &Value) -> Value {
    time.as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|t| json!((chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds()))
        .unwrap_or(Value::Null)
}

pub(super) async fn read_library_route(
    ctx: &Context,
    serial: &str,
) -> crate::managed_catalog::Result<Option<ActiveLibraryRoute>> {
    if ctx.owner.is_some()
        && let Some((_, route)) = ctx.catalog.get_active_managed_library(serial).await?
    {
        return Ok(Some(route));
    }
    Ok(ctx.route(serial))
}

/// File metadata reads need the active namespace, not a local writer.
/// Keep the existing missing-library response of each wire endpoint.
pub(super) async fn file_route(
    ctx: &Context,
    serial: &str,
    missing: &'static str,
) -> Result<ActiveLibraryRoute, Response> {
    read_library_route(ctx, serial)
        .await
        .map_err(catalog_error)?
        .ok_or_else(|| reply(StatusCode::NOT_FOUND, json!({"error":missing})))
}

pub(super) async fn library_view(
    ctx: &Context,
    serial: &str,
    route: ActiveLibraryRoute,
    details: bool,
) -> crate::managed_catalog::Result<Value> {
    let mut view = ctx
        .catalog
        .active_library_management_view(serial, route)
        .await?;
    let inventory = inventory::snapshot_from_view(ctx, serial, &view);
    let status = &inventory.status;
    let drives = status.management["inventory"]["drives"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|drive| drive["serial"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    let extra = crate::daemon::management::library_inventory_view(serial, &drives, status);
    for (key, value) in extra.as_object().expect("library view") {
        if !view.as_object().expect("library row").contains_key(key) {
            view[key] = value.clone();
        }
    }
    view["inventory_age_seconds"] = age(&view["inventory"]["observed_at"]);
    view["inventory_observation"] = inventory.observation;
    if view["drive_level_ha"] == true {
        view["inventory_owner_current"] =
            view["inventory_observation"]["owner_matches_current"].clone();
    }
    view["num_of_volumes"] = view["inventory"]["volumes"]
        .as_array()
        .map(|v| json!(v.len()))
        .unwrap_or(Value::Null);
    view["num_of_drives"] = view["inventory"]["drives"]
        .as_array()
        .map(|v| json!(v.len()))
        .unwrap_or(Value::Null);
    let mut nodes = Vec::new();
    let mut active = Value::Null;
    if let Some(owner) = &ctx.owner {
        let peers = owner.peers.iter().collect::<BTreeMap<_, _>>();
        for (id, address) in peers {
            let reported = status.candidates.get(id);
            nodes.push(json!({"id":id,"endpoint":address,"reported_eligible":reported.map(|v|v.eligible),"reported_drives":reported.map(|v|v.drives)}));
        }
        if !status.shutting_down
            && !status.catalog_pending
            && status.executor_ready
            && (view["drive_level_ha"] == true
                || status.catalog_frozen_index == Some(route.frozen_index))
            && let Some(e) = status.executor.as_ref().filter(|e| {
                e.fenced
                    && e.node > 0
                    && view["inventory_owner_current"] == true
                    && owner.peers.contains_key(&e.node)
            })
        {
            active = json!(e.node);
        }
    }
    if view["drive_level_ha"] == true
        && let Some(handoff) = ctx.catalog.library_handoff(serial, route, None).await?
    {
        view["lifecycle_state"] = json!(handoff.phase);
        if handoff.phase == crate::managed_catalog::LibraryHandoffPhase::Released {
            active = Value::Null;
        }
    }
    view["nodes"] = json!(nodes);
    view["active_node"] = active;
    let local_attached = ctx.owner.as_ref().map(|_| ctx.contains_route(serial));
    view["local_attached"] = json!(local_attached);
    view["execution_readiness"] = if local_attached == Some(false) {
        json!("unattached")
    } else {
        json!("unknown")
    };
    if !details && !view["inventory"].is_null() {
        view["inventory"] = json!({"owner":view["inventory"]["owner"],"round":view["inventory"]["round"],"observed_at":view["inventory"]["observed_at"]});
    }
    Ok(view)
}
pub(super) async fn libraries(State(ctx): State<Arc<Context>>, request: Request) -> Response {
    let _permit = match pools::budget(&ctx) {
        Ok(v) => v,
        Err(e) => return *e,
    };
    if let Err(e) = known_query(&request, &["library"]) {
        return *e;
    }
    let filter = match query_value(&request, "library") {
        Ok(v) => v,
        Err(e) => return invalid(e),
    };
    let routes = match filter {
        Some(serial) => match read_library_route(&ctx, serial).await {
            Ok(Some(route)) => BTreeMap::from([(serial.to_owned(), route)]),
            Ok(None) => BTreeMap::new(),
            Err(error) => return pools::failure(error),
        },
        None => match ctx.catalog_routes().await {
            Ok(routes) => routes,
            Err(error) => return pools::failure(error),
        },
    };
    if filter.is_some_and(|v| !routes.contains_key(v)) {
        return reply(StatusCode::NOT_FOUND, json!({"error":"library_not_found"}));
    }
    let mut items = Vec::new();
    for (serial, route) in routes
        .iter()
        .filter(|(s, _)| filter.is_none_or(|f| f == s.as_str()))
    {
        match library_view(&ctx, serial, *route, false).await {
            Ok(v) => items.push(v),
            Err(e) => return pools::failure(e),
        }
    }
    reply(StatusCode::OK, json!({"version":1,"items":items}))
}
pub(super) async fn library(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let _permit = match pools::budget(&ctx) {
        Ok(permit) => permit,
        Err(e) => return *e,
    };
    let route = match read_library_route(&ctx, &serial).await {
        Ok(Some(route)) => route,
        Ok(None) => return reply(StatusCode::NOT_FOUND, json!({"error":"library_not_found"})),
        Err(error) => return pools::failure(error),
    };
    if let Err(e) =
        pools::namespace(request.headers(), route).and_then(|()| known_query(&request, &[]))
    {
        return *e;
    }
    match library_view(&ctx, &serial, route, true).await {
        Ok(v) => reply(
            StatusCode::OK,
            json!({"version":1,"library_serial":serial,"namespace":route.route.namespace.to_string(),"library":v}),
        ),
        Err(e) => pools::failure(e),
    }
}
fn pool_selector(request: &Request) -> Result<Option<String>, Box<Response>> {
    query_value(request, "pool")
        .map(|value| value.map(http::percent_decode))
        .map_err(|e| Box::new(invalid(e)))
}

async fn resources(
    ctx: Arc<Context>,
    serial: String,
    request: Request,
    drives: bool,
    target: Option<String>,
) -> Response {
    let (_permit, route) = match scoped_metadata(&ctx, &serial)
        .await
        .and_then(|scope| validate_metadata_request(&request, &[], scope))
    {
        Ok(value) => value,
        Err(error) => return *error,
    };
    let view = match library_view(&ctx, &serial, route, true).await {
        Ok(value) => value,
        Err(error) => return pools::failure(error),
    };
    let source = if drives {
        &view["inventory"]["drives"]
    } else {
        &view["nodes"]
    };
    let mut items = Vec::new();
    for item in source.as_array().into_iter().flatten() {
        let mut item = item.clone();
        if drives {
            let Some(id) = item["serial"].as_str().map(str::to_owned) else {
                return unavailable("驱动器观测缺少序列号");
            };
            if target.as_ref().is_some_and(|target| target != &id) {
                continue;
            }
            item["policy"] = match ctx
                .catalog
                .active_resource_policy(&serial, route, "drive", &id)
                .await
            {
                Ok(policy) => policy,
                Err(error) => return pools::failure(error),
            };
            item["write_restrictions"] = match ctx
                .catalog
                .active_drive_write_restrictions(&serial, route, &id)
                .await
            {
                Ok(value) => value,
                Err(error) => return pools::failure(error),
            };
        } else {
            if target.as_ref().is_some_and(|target| {
                item["id"].as_u64().map(|id| id.to_string()).as_ref() != Some(target)
            }) {
                continue;
            }
            item["active"] = json!(item["id"] == view["active_node"]);
        }
        items.push(item);
    }
    if target.is_some() && items.len() != 1 {
        return reply(StatusCode::NOT_FOUND, json!({"error":"resource_not_found"}));
    }
    let mut result = json!({"version":1,"library_serial":serial,"namespace":route.route.namespace.to_string(),
        "inventory_observation":view["inventory"].as_object().map(|_|json!({"observed_at":view["inventory"]["observed_at"],"owner":view["inventory"]["owner"],"round":view["inventory"]["round"],"owner_current":view["inventory_owner_current"]})),
        "active_node":view["active_node"]});
    if target.is_some() {
        result["item"] = items.remove(0);
    } else {
        result["items"] = json!(items);
    }
    reply(StatusCode::OK, result)
}

pub(super) async fn drives(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let loaded = ctx.drives_for_library(&serial);
    if !loaded.is_empty() {
        return loaded_drives(&ctx, &serial, None, request, &loaded).await;
    }
    resources(ctx, serial, request, true, None).await
}
pub(super) async fn drive(
    State(ctx): State<Arc<Context>>,
    Path((serial, target)): Path<(String, String)>,
    request: Request,
) -> Response {
    let loaded = ctx.drives_for_library(&serial);
    if !loaded.is_empty() {
        return loaded_drives(&ctx, &serial, Some(&target), request, &loaded).await;
    }
    resources(ctx, serial, request, true, Some(target)).await
}

async fn loaded_drives(
    ctx: &Context,
    serial: &str,
    target: Option<&str>,
    request: Request,
    drives: &[crate::daemon::drive::DriveHandle],
) -> Response {
    let (_permit, route) = match scoped(ctx, serial, &request, &[]) {
        Ok(value) => value,
        Err(error) => return *error,
    };
    if let Ok(Some(handoff)) = ctx.catalog.library_handoff(serial, route, None).await
        && !matches!(
            handoff.phase,
            crate::managed_catalog::LibraryHandoffPhase::Online
        )
    {
        let items: Vec<_> = drives.iter()
            .filter(|drive| drive.library == serial && target.is_none_or(|id| id == drive.drive))
            .map(|drive| json!({"serial":drive.drive,"state":handoff.phase,"operation":handoff.operation}))
            .collect();
        let base = json!({"version":1,"library_serial":serial,"namespace":route.route.namespace});
        return if target.is_some() {
            match items.into_iter().next() {
                Some(item) => {
                    let mut result = base;
                    result["item"] = item;
                    reply(StatusCode::OK, result)
                }
                None => reply(StatusCode::NOT_FOUND, json!({"error":"resource_not_found"})),
            }
        } else {
            let mut result = base;
            result["items"] = json!(items);
            reply(StatusCode::OK, result)
        };
    }
    let mut items = Vec::new();
    for drive in drives
        .iter()
        .filter(|d| d.library == serial && target.is_none_or(|t| t == d.drive))
    {
        let snapshot = match ctx
            .catalog
            .drive_read_status(serial, route, &drive.drive)
            .await
        {
            Ok(value) => value,
            Err(error) => return catalog_error(error),
        };
        let owner = snapshot.owner;
        let idle = snapshot.idle;
        let paused = snapshot.paused;
        let movement = snapshot.recall.as_ref();
        let status = drive
            .context
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ready = !paused
            && status.executor_ready
            && !status.shutting_down
            && !status.catalog_pending
            && status.executor.as_ref().is_some_and(|e| {
                e.fenced
                    && owner
                        .as_ref()
                        .map(|o| o.claim)
                        .or(idle)
                        .is_some_and(|claim| {
                            e.node == u64::from(claim.node) && e.round == claim.round
                        })
                    && (e.node != status.id
                        || drive.context.files.serving_deadline(e.round).is_some())
            });
        let mut item = json!({"serial":drive.drive,"owner":status.executor.as_ref().map(|e|e.node),
        "owner_epoch":status.executor.as_ref().map(|e|e.round),
        "state":if paused || movement.is_some_and(|r| !r.unstarted()) {"recovering"}
            else if ready && idle.is_some() {"idle"}
            else if ready {"ready"} else if status.executor.is_some() {"recovering"} else {"unavailable"},
        "volume":owner.map(|o|o.volume),
        "recall":movement.map(|r|{
            let mut value=json!({"operation":r.id,"state":r.phase.state(),"volume":r.volume});
            if r.unload_rejection.is_some(){
                value["state"]=json!("recovering");
                value["reason"]=json!("device_rejected");
            }
            value
        })});
        if paused {
            item["reason"] = json!("identity_unverified");
        }
        items.push(item);
    }
    let mut result = json!({"version":1,"library_serial":serial,"namespace":route.route.namespace});
    if target.is_some() {
        let Some(item) = items.pop() else {
            return reply(StatusCode::NOT_FOUND, json!({"error":"resource_not_found"}));
        };
        result["item"] = item;
    } else {
        result["items"] = json!(items);
    }
    reply(StatusCode::OK, result)
}
pub(super) async fn participants(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    resources(ctx, serial, request, false, None).await
}
pub(super) async fn participant(
    State(ctx): State<Arc<Context>>,
    Path((serial, target)): Path<(String, String)>,
    request: Request,
) -> Response {
    resources(ctx, serial, request, false, Some(target)).await
}
async fn selected_pool(
    ctx: &Context,
    serial: &str,
    route: ActiveLibraryRoute,
    selector: Option<&str>,
) -> Result<Option<Uuid>, Box<Response>> {
    let Some(selector) = selector else {
        return Ok(None);
    };
    match pools::resolve(ctx, serial, route, selector).await {
        Ok(Some(pool)) => Ok(Some(pool.id)),
        Ok(None) => Err(Box::new(reply(
            StatusCode::NOT_FOUND,
            json!({"error":"pool_not_found"}),
        ))),
        Err(error) => Err(error),
    }
}
fn cursor_prefix(serial: &str, route: ActiveLibraryRoute, pool: Option<Uuid>) -> Vec<u8> {
    let mut p = b"T1/".to_vec();
    p.extend_from_slice(&(serial.len() as u64).to_be_bytes());
    p.extend_from_slice(serial.as_bytes());
    p.extend_from_slice(route.route.namespace.as_bytes());
    p.extend_from_slice(pool.unwrap_or(Uuid::nil()).as_bytes());
    p
}
fn encode_cursor(
    serial: &str,
    route: ActiveLibraryRoute,
    pool: Option<Uuid>,
    barcode: &str,
) -> String {
    let mut p = cursor_prefix(serial, route, pool);
    p.extend_from_slice(barcode.as_bytes());
    URL_SAFE_NO_PAD.encode(p)
}
fn decode_cursor(
    serial: &str,
    route: ActiveLibraryRoute,
    pool: Option<Uuid>,
    encoded: &str,
) -> Result<String, Box<Response>> {
    if encoded.len() > 512 {
        return Err(Box::new(invalid("磁带分页游标过长")));
    }
    let raw = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| Box::new(invalid("磁带分页游标无效")))?;
    let p = cursor_prefix(serial, route, pool);
    raw.strip_prefix(p.as_slice())
        .filter(|v| !v.is_empty())
        .and_then(|v| String::from_utf8(v.to_vec()).ok())
        .ok_or_else(|| Box::new(invalid("磁带游标的库、命名空间或池不符")))
}
pub(super) async fn tapes(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let (_permit, route) = match scoped_metadata(&ctx, &serial)
        .await
        .and_then(|scope| validate_metadata_request(&request, &["pool", "limit", "after"], scope))
    {
        Ok(v) => v,
        Err(e) => return *e,
    };
    let selector = match pool_selector(&request) {
        Ok(v) => v,
        Err(e) => return *e,
    };
    let pool = match selected_pool(&ctx, &serial, route, selector.as_deref()).await {
        Ok(v) => v,
        Err(e) => return *e,
    };
    let limit = match query_value(&request, "limit") {
        Ok(None) => 100,
        Ok(Some(v)) => match v.parse::<usize>() {
            Ok(n) if (1..=100).contains(&n) => n,
            _ => return invalid("磁带分页limit须在1..=100"),
        },
        Err(e) => return invalid(e),
    };
    let after = match query_value(&request, "after") {
        Ok(None) => None,
        Ok(Some(v)) => match decode_cursor(&serial, route, pool, v) {
            Ok(v) => Some(v),
            Err(e) => return *e,
        },
        Err(e) => return invalid(e),
    };
    match ctx
        .catalog
        .active_tape_page_for_route(&serial, route, pool, after.as_deref(), limit)
        .await
    {
        Ok(mut v) => {
            let status = match inventory::snapshot(&ctx, &serial, route).await {
                Ok(value) => value,
                Err(error) => return pools::failure(error),
            };
            for row in v["items"].as_array_mut().expect("catalog tape page") {
                if let Err(error) = inventory::enrich_tape(&ctx, &serial, route, &status, row).await
                {
                    return pools::failure(error);
                }
            }
            if let Some(b) = v["next"].as_str() {
                v["next"] = json!(encode_cursor(&serial, route, pool, b));
            }
            reply(StatusCode::OK, v)
        }
        Err(e) => pools::failure(e),
    }
}
pub(super) async fn tape(
    State(ctx): State<Arc<Context>>,
    Path((serial, barcode)): Path<(String, String)>,
    request: Request,
) -> Response {
    let (_permit, route) = match scoped_metadata(&ctx, &serial)
        .await
        .and_then(|scope| validate_metadata_request(&request, &["pool"], scope))
    {
        Ok(v) => v,
        Err(e) => return *e,
    };
    let selector = match pool_selector(&request) {
        Ok(v) => v,
        Err(e) => return *e,
    };
    let pool = match selected_pool(&ctx, &serial, route, selector.as_deref()).await {
        Ok(v) => v,
        Err(e) => return *e,
    };
    match ctx
        .catalog
        .active_tape_for_route(&serial, route, &barcode)
        .await
    {
        Ok(Some(mut value))
            if pool.is_none_or(|p| value["assignment"]["pool"] == p.to_string()) =>
        {
            let status = match inventory::snapshot(&ctx, &serial, route).await {
                Ok(value) => value,
                Err(error) => return pools::failure(error),
            };
            if let Err(error) =
                inventory::enrich_tape(&ctx, &serial, route, &status, &mut value).await
            {
                return pools::failure(error);
            }
            reply(
                StatusCode::OK,
                json!({"version":1,"library_serial":serial,"namespace":route.route.namespace.to_string(),"tape":value}),
            )
        }
        Ok(_) => reply(StatusCode::NOT_FOUND, json!({"error":"tape_not_found"})),
        Err(e) => pools::failure(e),
    }
}

// Pool hierarchy delegates to the same scoped reader and cursor protocol.
fn pool_request(mut request: Request, pool: &str) -> Result<Request, Box<Response>> {
    known_query(&request, &["limit", "after"])?;
    let id = Uuid::parse_str(pool)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == pool)
        .ok_or_else(|| Box::new(invalid("池UUID无效")))?;
    let query = request
        .uri()
        .query()
        .filter(|query| !query.is_empty())
        .map(|query| format!("{query}&"))
        .unwrap_or_default();
    *request.uri_mut() = format!("/admin/tapes?{query}pool={id}")
        .parse()
        .map_err(|_| Box::new(invalid("磁带查询路径无效")))?;
    Ok(request)
}
pub(super) async fn pool_tapes(
    state: State<Arc<Context>>,
    Path((serial, pool)): Path<(String, String)>,
    request: Request,
) -> Response {
    let request = match pool_request(request, &pool) {
        Ok(value) => value,
        Err(error) => return *error,
    };
    tapes(state, Path(serial), request).await
}
pub(super) async fn pool_tape(
    state: State<Arc<Context>>,
    Path((serial, pool, barcode)): Path<(String, String, String)>,
    request: Request,
) -> Response {
    if let Err(error) = known_query(&request, &[]) {
        return *error;
    }
    let request = match pool_request(request, &pool) {
        Ok(value) => value,
        Err(error) => return *error,
    };
    tape(state, Path((serial, barcode)), request).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tape_cursors_bind_library_namespace_and_pool() {
        let route = ActiveLibraryRoute {
            route: crate::managed_catalog::PreparedLibraryRoute {
                namespace: Uuid::new_v4(),
                revision: 1,
            },
            frozen_index: 90,
            certificate_sha256: [1; 32],
            initial_owner_epoch: 91,
        };
        let pool = Uuid::new_v4();
        let cursor = encode_cursor("LIB_A", route, Some(pool), "T003L8");
        assert_eq!(
            decode_cursor("LIB_A", route, Some(pool), &cursor).unwrap(),
            "T003L8"
        );
        assert!(decode_cursor("LIB_B", route, Some(pool), &cursor).is_err());
        assert!(decode_cursor("LIB_A", route, None, &cursor).is_err());
        assert!(decode_cursor("LIB_A", route, Some(Uuid::new_v4()), &cursor).is_err());
        let mut changed = route;
        changed.route.namespace = Uuid::new_v4();
        assert!(decode_cursor("LIB_A", changed, Some(pool), &cursor).is_err());
        assert!(decode_cursor("LIB_A", route, Some(pool), &"x".repeat(513)).is_err());
    }
}
