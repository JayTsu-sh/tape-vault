use super::*;
use crate::library_task_id::LibraryTaskId;
use crate::managed_catalog::{
    LibraryHandoff, LibraryOnboardRecord, library_task_history::LibraryTaskReceipt,
};

fn cluster_scope(ctx: &Context) -> bool {
    ctx.owner.is_some() || ctx.discover_replica_member_routes
}

fn task_missing() -> Response {
    reply(
        StatusCode::NOT_FOUND,
        json!({"error":"library_task_not_found"}),
    )
}

fn outside_scope() -> Response {
    reply(
        StatusCode::NOT_FOUND,
        json!({"error":"library_task_scope_unavailable"}),
    )
}

fn onboard_view(record: LibraryOnboardRecord) -> Value {
    let id = LibraryTaskId {
        serial: record.changer_serial.clone(),
        namespace: record.namespace,
        operation: None,
    };
    let mut value = json!(record);
    value["task_id"] = json!(id.to_string());
    value["kind"] = json!("library-onboard");
    value
}

fn handoff_view(record: LibraryHandoff) -> Value {
    let id = LibraryTaskId {
        serial: record.library_serial.clone(),
        namespace: record.namespace,
        operation: Some(record.operation),
    };
    let kind = if record.release.is_some() {
        "library-acquire"
    } else {
        "library-release"
    };
    let mut value = json!(record);
    value["task_id"] = json!(id.to_string());
    value["kind"] = json!(kind);
    value
}

fn task_view(record: LibraryTaskReceipt) -> Value {
    match record {
        LibraryTaskReceipt::Onboard(record) => onboard_view(record),
        LibraryTaskReceipt::Handoff(record) => handoff_view(record),
    }
}

pub(super) async fn libraries(State(ctx): State<Arc<Context>>, request: Request) -> Response {
    let _permit = match pools::budget(&ctx) {
        Ok(permit) => permit,
        Err(error) => return *error,
    };
    if !cluster_scope(&ctx) {
        return outside_scope();
    }
    if let Err(error) = queries::known_query(&request, &["after"]) {
        return *error;
    }
    let after = match query_value(&request, "after") {
        Ok(after) => after,
        Err(error) => return invalid(error),
    };
    if let Some(after) = after
        && let Err(error) = crate::library::validate_physical_serial(after)
    {
        return invalid(error);
    }
    const LIMIT: usize = 64;
    let page = match ctx
        .catalog
        .managed_library_serials_page(after, LIMIT + 1)
        .await
    {
        Ok(page) => page,
        Err(error) => return pools::failure(error),
    };
    let mut serials: std::collections::BTreeSet<_> = page.into_iter().collect();
    match ctx.catalog.lifecycle_serials_page(after, LIMIT + 1).await {
        Ok(page) => serials.extend(page),
        Err(error) => return pools::failure(error),
    }
    let next =
        (serials.len() > LIMIT).then(|| serials.iter().nth(LIMIT - 1).expect("full page").clone());
    let serials: Vec<_> = serials.into_iter().take(LIMIT).collect();
    reply(
        StatusCode::OK,
        json!({"version":1,"libraries":serials,"next":next}),
    )
}

pub(super) async fn show(
    State(ctx): State<Arc<Context>>,
    Path(text): Path<String>,
    request: Request,
) -> Response {
    let _permit = match pools::budget(&ctx) {
        Ok(permit) => permit,
        Err(error) => return *error,
    };
    if let Err(error) = queries::known_query(&request, &[]) {
        return *error;
    }
    let id = match text.parse::<LibraryTaskId>() {
        Ok(id) => id,
        Err(error) => return invalid(error),
    };
    if !cluster_scope(&ctx)
        && ctx
            .route(&id.serial)
            .is_none_or(|route| route.route.namespace != id.namespace)
    {
        return outside_scope();
    }
    match ctx.catalog.lifecycle_task(&id).await {
        Ok(Some(value)) => reply(StatusCode::OK, task_view(value)),
        Ok(None) => task_missing(),
        Err(error) => pools::failure(error),
    }
}

pub(super) async fn list(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let _permit = match pools::budget(&ctx) {
        Ok(permit) => permit,
        Err(error) => return *error,
    };
    if let Err(error) = queries::known_query(&request, &["scope", "after"]) {
        return *error;
    }
    match query_value(&request, "scope") {
        Ok(Some("global")) if !cluster_scope(&ctx) => return outside_scope(),
        Ok(Some("global") | None) => {}
        Ok(Some(_)) => return invalid("生命周期任务查询范围无效"),
        Err(error) => return invalid(error),
    }
    let scope = if cluster_scope(&ctx) {
        None
    } else {
        let Some(route) = ctx.route(&serial) else {
            return outside_scope();
        };
        Some(route.route.namespace)
    };
    let mut cursor_scope = Vec::with_capacity(17);
    match scope {
        None => cursor_scope.push(b'g'),
        Some(namespace) => {
            cursor_scope.push(b's');
            cursor_scope.extend_from_slice(namespace.as_bytes());
        }
    }
    let after = match query_value(&request, "after") {
        Ok(Some(value)) if value.len() <= 512 => match URL_SAFE_NO_PAD.decode(value) {
            Ok(value) if value.starts_with(&cursor_scope) => Some(value),
            Ok(value) if matches!(value.first(), Some(b'g' | b's')) => return outside_scope(),
            _ => return invalid("生命周期任务游标无效"),
        },
        Ok(Some(_)) => return invalid("生命周期任务游标过长"),
        Ok(None) => None,
        Err(error) => return invalid(error),
    };
    match ctx
        .catalog
        .lifecycle_task_page(
            &serial,
            scope,
            after.as_ref().map(|value| &value[cursor_scope.len()..]),
        )
        .await
    {
        Ok(Some((page, active_namespace))) => reply(
            StatusCode::OK,
            json!({
                "version":1, "library_serial":serial,
                "items":page.items.into_iter().map(task_view).collect::<Vec<_>>(),
                "active_management":active_namespace.is_some(),
                "management_namespace":active_namespace,
                "next":page.next.map(|cursor| {
                    cursor_scope.extend_from_slice(&cursor);
                    URL_SAFE_NO_PAD.encode(cursor_scope)
                })
            }),
        ),
        Ok(None) => task_missing(),
        Err(error) => pools::failure(error),
    }
}
