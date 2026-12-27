use super::*;
use crate::library_task_id::LibraryTaskId;
use crate::managed_catalog::{LibraryHandoff, LibraryOnboardRecord};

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

pub(super) async fn libraries(State(ctx): State<Arc<Context>>, request: Request) -> Response {
    let _permit = match pools::budget(&ctx) {
        Ok(permit) => permit,
        Err(error) => return *error,
    };
    if let Err(error) = queries::known_query(&request, &[]) {
        return *error;
    }
    let mut serials: std::collections::BTreeSet<_> = ctx.routes_snapshot().into_keys().collect();
    if cluster_scope(&ctx) {
        let mut after = None;
        loop {
            let page = match ctx
                .catalog
                .managed_library_serials_page(after.as_deref(), 64)
                .await
            {
                Ok(page) => page,
                Err(error) => return catalog_error(error),
            };
            if page.len() < 64 {
                serials.extend(page);
                break;
            }
            after = page.last().cloned();
            serials.extend(page);
        }
    }
    reply(StatusCode::OK, json!({"version":1,"libraries":serials}))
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
    let result = match id.operation {
        None => ctx
            .catalog
            .get_library_onboard_by_serial(&id.serial)
            .await
            .map(|row| {
                row.filter(|row| row.namespace == id.namespace)
                    .map(onboard_view)
            }),
        Some(operation) => ctx
            .catalog
            .library_handoff_receipt(&id.serial, id.namespace, operation)
            .await
            .map(|row| row.map(handoff_view)),
    };
    match result {
        Ok(Some(value)) => reply(StatusCode::OK, value),
        Ok(None) => task_missing(),
        Err(error) => catalog_error(error),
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
    if let Err(error) = queries::known_query(&request, &["after"]) {
        return *error;
    }
    let after = match query_value(&request, "after") {
        Ok(Some(value)) if value.len() <= 512 => match URL_SAFE_NO_PAD.decode(value) {
            Ok(value) => Some(value),
            Err(_) => return invalid("交还任务游标无效"),
        },
        Ok(Some(_)) => return invalid("交还任务游标过长"),
        Ok(None) => None,
        Err(error) => return invalid(error),
    };
    if !cluster_scope(&ctx) && ctx.route(&serial).is_none() {
        return outside_scope();
    }
    let onboard = match ctx.catalog.get_library_onboard_by_serial(&serial).await {
        Ok(row) => row,
        Err(error) => return catalog_error(error),
    };
    let namespace = if cluster_scope(&ctx) {
        match ctx.catalog.registered_library_namespace(&serial).await {
            Ok(namespace) => {
                namespace.or_else(|| ctx.route(&serial).map(|route| route.route.namespace))
            }
            Err(error) => return catalog_error(error),
        }
    } else {
        ctx.route(&serial).map(|route| route.route.namespace)
    };
    let Some(namespace) = namespace else {
        return task_missing();
    };
    let page = match ctx
        .catalog
        .library_handoff_receipts(&serial, namespace, after.as_deref())
        .await
    {
        Ok(page) => page,
        Err(error) => return catalog_error(error),
    };
    let mut items = Vec::new();
    if after.is_none()
        && let Some(record) = onboard.filter(|record| record.namespace == namespace)
    {
        items.push(onboard_view(record));
    }
    items.extend(page.items.into_iter().map(handoff_view));
    let active_management = match ctx.catalog.active_library_route(&serial).await {
        Ok(route) => route.is_some_and(|route| route.route.namespace == namespace),
        Err(CatalogError::Incomplete) => false,
        Err(error) => return catalog_error(error),
    };
    reply(
        StatusCode::OK,
        json!({
            "version":1, "library_serial":serial, "items":items,
            "active_management":active_management,
            "next":page.next.map(|cursor| URL_SAFE_NO_PAD.encode(cursor))
        }),
    )
}
