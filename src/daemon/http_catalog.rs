//! 空库原生初始化的 Raft 目录操作。
use super::*;

pub(super) fn handle(
    method: &str,
    path: &str,
    length: Option<u64>,
    reader: &mut dyn Read,
    conn: &mut Response,
    ctx: &HttpContext,
) -> std::io::Result<()> {
    if method == "GET"
        && matches!(
            path,
            "/admin/catalog/current" | "/admin/catalog/current/audit"
        )
    {
        let s = ctx.status.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if path.ends_with("/audit") {
            match ctx.files.catalog_cutover_audit() {
                Ok(audit) => respond_json(
                    conn,
                    200,
                    "",
                    json!({"source":"local_sqlite","answered_by":s.id,
                        "control_applied_index":s.applied_index,
                        "directory_applied_index":audit.applied_index,
                        "quiesce_index":s.catalog_quiesce_index,
                        "frozen_index":s.catalog_frozen_index,
                        "projected_frozen_index":audit.frozen_index,
                        "executor_present":s.executor.is_some(),
                        "catalog_pending":s.catalog_pending,
                        "has_staging":audit.has_staging,
                        "has_unresolved_file_tasks":audit.has_unresolved_file_tasks,
                        "frozen_projection_caught_up":s.catalog_frozen_index.is_some_and(|index| audit.frozen_index == Some(index) && audit.applied_index >= index)}),
                )?,
                Err(e) => respond_json(
                    conn,
                    503,
                    "",
                    json!({"error":"catalog_unavailable","detail":e.to_string()}),
                )?,
            }
            return Ok(());
        }
        return respond_json(
            conn,
            200,
            "",
            json!({"authority":"raft_sqlite","quiesce_index":s.catalog_quiesce_index,"frozen_index":s.catalog_frozen_index}),
        );
    }
    if method == "POST"
        && matches!(
            path,
            "/admin/catalog/current/quiesce" | "/admin/catalog/current/freeze"
        )
    {
        let len = length.unwrap_or(0);
        if len > 16384 {
            respond_json(
                conn,
                413,
                "",
                json!({"error":"too_large","detail":"管理请求体最多 16 KiB"}),
            )?;
            return Ok(());
        }
        let mut bytes = vec![0; len as usize];
        reader.read_exact(&mut bytes)?;
        let params = if bytes.is_empty() {
            json!({})
        } else {
            match serde_json::from_slice::<Value>(&bytes) {
                Ok(p) if p.is_object() => p,
                _ => {
                    respond_json(
                        conn,
                        400,
                        "",
                        json!({"error":"bad_json","detail":"请求体必须是 JSON 对象"}),
                    )?;
                    return Ok(());
                }
            }
        };
        if params["confirm"] != true {
            return respond_json(
                conn,
                400,
                "",
                json!({"error":"confirmation_required","detail":"目录初始化操作须显式 confirm=true"}),
            );
        }
        let command = if path.ends_with("/quiesce") {
            Command::CatalogQuiesce
        } else {
            let Some(quiesce_index) = params["quiesce_index"].as_u64().filter(|i| *i > 0) else {
                return respond_json(
                    conn,
                    400,
                    "",
                    json!({"error":"bad_request","detail":"冻结目录须提供有效的 quiesce_index"}),
                );
            };
            Command::CatalogFreeze { quiesce_index }
        };
        return admin(conn, ctx, command);
    }
    respond_json(conn, 404, "", json!({"error":"not_found"}))
}
