use clap::Args;
use serde_json::Value;
use tape_rs::client::Client;

#[derive(Args, Default)]
pub struct ListOutput {
    #[arg(long, conflicts_with = "jsonpp")]
    json: bool,
    #[arg(long)]
    jsonpp: bool,
    #[arg(long)]
    no_header: bool,
}

#[derive(Args, Default)]
pub struct ShowOutput {
    /// 只显示指定属性
    #[arg(short = 'a', long)]
    pub attribute: Option<String>,
    #[arg(long, conflicts_with = "jsonpp")]
    json: bool,
    #[arg(long)]
    jsonpp: bool,
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => "-".into(),
        Value::String(v) => v.replace(['\n', '\r', '\t'], " "),
        other => other.to_string(),
    }
}

fn json(value: &Value, compact: bool, pretty: bool) -> bool {
    if compact {
        println!("{value}");
    } else if pretty {
        println!("{}", serde_json::to_string_pretty(value).unwrap());
    }
    compact || pretty
}

pub fn libraries(value: Value, output: ListOutput) -> Result<(), Box<dyn std::error::Error>> {
    let items = value["items"].as_array().ok_or("带库清单缺少items数组")?;
    for row in items {
        if row["library_serial"].as_str().is_none_or(str::is_empty) {
            return Err("带库清单缺少序列号".into());
        }
    }
    if json(&value, output.json, output.jsonpp) {
        return Ok(());
    }
    let rows: Vec<_> = items
        .iter()
        .map(|row| ["name", "model", "library_serial", "active_node"].map(|key| text(&row[key])))
        .collect();
    print!(
        "{}",
        super::table::render(
            ["Library name", "Model", "Serial number", "Active node"],
            &rows,
            &[3],
            !output.no_header
        )
    );
    Ok(())
}

fn join_strings(value: &Value) -> String {
    let items: Vec<&str> = value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if items.is_empty() {
        "-".into()
    } else {
        items.join(",")
    }
}

fn format_nodes_summary(row: &Value) -> String {
    let total_drives = row["drive_serials"].as_array().map(Vec::len).unwrap_or(0);
    let parts: Vec<String> = row["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|node| {
            let id = text(&node["node_id"]);
            let ch = if node["changer_visible"].as_bool() == Some(true) {
                "changer,"
            } else {
                ""
            };
            let visible = node["visible_drives"].as_array().map(Vec::len).unwrap_or(0);
            format!("{id}({ch}{visible}/{total_drives})")
        })
        .collect();
    if parts.is_empty() {
        "-".into()
    } else {
        parts.join(" ")
    }
}

fn format_pr_summary(row: &Value) -> String {
    let items = row["pr_status"].as_array();
    let Some(items) = items else {
        return "-".into();
    };
    if items.is_empty() {
        return "unknown".into();
    }
    let occupied: Vec<&str> = items
        .iter()
        .filter(|item| item["pr_occupied"].as_bool() == Some(true))
        .filter_map(|item| item["serial"].as_str())
        .collect();
    if !occupied.is_empty() {
        return format!("occupied({})", occupied.join(","));
    }
    if items
        .iter()
        .any(|item| item["pr_occupied"].as_bool() == Some(true))
    {
        return "occupied".into();
    }
    if items.iter().any(|item| item["error"].is_string()) {
        return "error".into();
    }
    if items
        .iter()
        .any(|item| item["pr_unsupported"].as_bool() == Some(true))
    {
        return "unsupported".into();
    }
    if items
        .iter()
        .any(|item| item["visible"].as_bool() != Some(true))
    {
        return "unknown".into();
    }
    if items.iter().all(|item| {
        item["visible"].as_bool() == Some(true)
            && item["pr_occupied"].as_bool() == Some(false)
            && item["pr_unsupported"].as_bool() == Some(false)
            && item["error"].is_null()
    }) {
        return "clear".into();
    }
    "unknown".into()
}

fn format_blocking_reasons(row: &Value) -> String {
    let parts: Vec<String> = row["blocking_reasons"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|reason| {
            let code = text(&reason["code"]);
            match reason["device_serial"].as_str() {
                Some(serial) if !serial.is_empty() => format!("{code}({serial})"),
                _ => code,
            }
        })
        .collect();
    if parts.is_empty() {
        "-".into()
    } else {
        parts.join("; ")
    }
}

fn warn_node_errors(node_errors: &[Value]) {
    if node_errors.is_empty() {
        return;
    }
    eprintln!("警告：以下节点发现失败或超时，当前结果可能不完整：");
    for err in node_errors {
        let node_id = text(&err["node_id"]);
        let endpoint = err["endpoint"].as_str().unwrap_or("-");
        let code = text(&err["code"]);
        let message = text(&err["message"]);
        eprintln!("  - 节点 {node_id} ({endpoint}) [{code}]: {message}");
    }
}

pub fn discover(value: Value, output: ListOutput) -> Result<(), Box<dyn std::error::Error>> {
    let candidates = value["candidates"]
        .as_array()
        .ok_or("带库发现响应缺少 candidates 数组")?;
    let node_errors = value["node_errors"]
        .as_array()
        .ok_or("带库发现响应缺少 node_errors 数组")?;

    if json(&value, output.json, output.jsonpp) {
        warn_node_errors(node_errors);
        return Ok(());
    }

    let rows: Vec<[String; 8]> = candidates
        .iter()
        .map(|row| {
            let vendor_product = format!(
                "{} {}",
                row["vendor"].as_str().unwrap_or(""),
                row["product"].as_str().unwrap_or("")
            )
            .trim()
            .to_owned();
            let eligible = match row["eligible"].as_bool() {
                Some(true) => "yes".into(),
                Some(false) => "no".into(),
                None => "-".into(),
            };
            [
                text(&row["changer_serial"]),
                if vendor_product.is_empty() {
                    "-".into()
                } else {
                    vendor_product
                },
                join_strings(&row["drive_serials"]),
                format_nodes_summary(row),
                join_strings(&row["changer_target_ports"]),
                format_pr_summary(row),
                eligible,
                format_blocking_reasons(row),
            ]
        })
        .collect();

    print!(
        "{}",
        super::table::render(
            [
                "Changer serial",
                "Vendor/Product",
                "Drives",
                "Nodes",
                "FC target ports",
                "PR",
                "Eligible",
                "Blocking reasons",
            ],
            &rows,
            &[],
            !output.no_header
        )
    );
    warn_node_errors(node_errors);
    for warning in value["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        eprintln!("警告：{warning}");
    }
    Ok(())
}

pub fn onboard_receipt(
    value: Value,
    compact_json: bool,
    pretty_json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if json(&value, compact_json, pretty_json) {
        return Ok(());
    }
    let phase = match value["phase"].as_str() {
        Some("onboarding") => "onboarding (纳管中，等待带库初始化与首次库存同步)".to_owned(),
        Some("blocked") => "blocked (已阻塞，修复原因后可按原机械手序列号重新提交)".to_owned(),
        Some("online") => "online (已上线)".to_owned(),
        _ => text(&value["phase"]),
    };
    let mut rows = vec![
        ["Changer serial".into(), text(&value["changer_serial"])],
        ["Name".into(), text(&value["name"])],
        ["Namespace".into(), text(&value["namespace"])],
        ["Phase".into(), phase],
        ["Auto resume".into(), text(&value["auto_resume"])],
        ["FC target port".into(), text(&value["changer_target_port"])],
        ["Drives".into(), join_strings(&value["drive_serials"])],
    ];
    if value.get("reason").is_some_and(|v| !v.is_null())
        || value["phase"].as_str() == Some("blocked")
    {
        rows.push(["Reason".into(), text(&value["reason"])]);
    }
    rows.push(["Updated at".into(), text(&value["updated_at_millis"])]);
    print!("{}", super::table::render(["", ""], &rows, &[], false));
    Ok(())
}

pub fn show(value: Value, output: ShowOutput) -> Result<(), Box<dyn std::error::Error>> {
    let payload = value.get("tape").unwrap_or(&value);
    let value = if let Some(attribute) = output.attribute {
        let field = payload.get(&attribute).ok_or("未知资源属性")?;
        serde_json::json!({attribute:field})
    } else {
        payload.clone()
    };
    if !json(&value, output.json, output.jsonpp) {
        let rows: Vec<_> = value
            .as_object()
            .ok_or("资源详情不是对象")?
            .iter()
            .map(|(key, value)| [key.clone(), text(value)])
            .collect();
        print!("{}", super::table::render(["", ""], &rows, &[], false));
    }
    Ok(())
}

pub fn tapes(
    client: &mut Client,
    fdb: &tape_rs::client::fdb::FdbClient,
    library: Option<&str>,
    pool: Option<&str>,
    output: ListOutput,
    unit: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    if unit.is_some() && (output.json || output.jsonpp) {
        return Err("--unit 不能与 JSON 输出同时使用".into());
    }
    let binary = unit.as_deref() == Some("binary");
    if unit
        .as_deref()
        .is_some_and(|s| s != "decimal" && s != "binary")
    {
        return Err("--unit 仅支持 decimal 或 binary".into());
    }
    let serial = if library.is_some() || pool.is_some() {
        Some(super::pool::library_from_client(client, library)?)
    } else {
        None
    };
    let pool = if let Some(selector) = pool {
        let (_, p) = super::pool::selected(fdb, serial.as_deref().unwrap(), selector)?;
        Some(
            p["id"]
                .as_str()
                .ok_or("池 UUID 缺失")?
                .parse::<uuid::Uuid>()?,
        )
    } else {
        None
    };
    let mut value = match serial.as_deref() {
        Some(serial) => fdb.tape_inventory_page(serial, pool, 100, None)?,
        None => client.admin_get("/admin/tapes?limit=100")?,
    };
    let mut rows = value["items"].as_array().ok_or("磁带清单无效")?.clone();
    let mut next = value["next"].as_str().map(str::to_owned);
    while let Some(token) = next {
        let page = match serial.as_deref() {
            Some(serial) => fdb.tape_inventory_page(serial, pool, 100, Some(&token))?,
            None => client.admin_get(&format!("/admin/tapes?limit=100&after={token}"))?,
        };
        rows.extend(
            page["items"]
                .as_array()
                .ok_or("磁带续页无效")?
                .iter()
                .cloned(),
        );
        next = page["next"].as_str().map(str::to_owned);
        if next.as_deref() == Some(token.as_str()) {
            return Err("磁带续页游标未推进".into());
        }
    }
    value["items"] = Value::Array(rows);
    value["next"] = Value::Null;
    if json(&value, output.json, output.jsonpp) {
        return Ok(());
    }
    let headers = [
        "Tape ID".into(),
        "Status".into(),
        "State".into(),
        format!("Usable({})", if binary { "GiB" } else { "GB" }),
        "Used".into(),
        "Available".into(),
        "Reclaimable%".into(),
        "Pool".into(),
        "Library".into(),
        "Location".into(),
        "Task ID".into(),
    ];
    let capacity = |v: &Value| {
        v.as_u64()
            .map(|n| {
                format!(
                    "{:.3}",
                    n as f64 / if binary { 1073741824.0 } else { 1000000000.0 }
                )
            })
            .unwrap_or("-".into())
    };
    let rows: Vec<_> = value["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            [
                text(&row["tapeid"]),
                text(&row["status"]),
                text(&row["state"]),
                capacity(&row["usable"]),
                capacity(&row["used"]),
                capacity(&row["available"]),
                text(&row["reclaimable"]),
                text(&row["poolname"]),
                text(&row["library"]),
                text(&row["location_kind"]),
                text(&row["task_id"]),
            ]
        })
        .collect();
    print!(
        "{}",
        super::table::render(headers, &rows, &[3, 4, 5, 6], !output.no_header)
    );
    Ok(())
}

pub fn tape(
    client: &mut Client,
    fdb: &tape_rs::client::fdb::FdbClient,
    library: Option<&str>,
    pool: Option<&str>,
    barcode: &str,
    output: ShowOutput,
) -> Result<(), Box<dyn std::error::Error>> {
    let serial = super::pool::library_from_client(client, library)?;
    let pool = if let Some(selector) = pool {
        let (_, p) = super::pool::selected(fdb, &serial, selector)?;
        Some(
            p["id"]
                .as_str()
                .ok_or("池 UUID 缺失")?
                .parse::<uuid::Uuid>()?,
        )
    } else {
        None
    };
    show(fdb.tape_inventory_entry(&serial, pool, barcode)?, output)
}

#[cfg(test)]
mod tests {
    use super::format_pr_summary;
    use serde_json::json;

    #[test]
    fn format_pr_summary_distinguishes_clear_occupied_error_unsupported_and_unknown() {
        let clear = json!({
            "pr_status": [
                {"serial": "CH-1", "visible": true, "pr_occupied": false, "pr_unsupported": false},
                {"serial": "DR-1", "visible": true, "pr_occupied": false, "pr_unsupported": false}
            ]
        });
        assert_eq!(format_pr_summary(&clear), "clear");

        let invisible = json!({
            "pr_status": [
                {"serial": "CH-1", "visible": true, "pr_occupied": false, "pr_unsupported": false},
                {"serial": "DR-MISSING", "visible": false, "pr_occupied": false, "pr_unsupported": false}
            ]
        });
        assert_eq!(format_pr_summary(&invisible), "unknown");

        let unsupported = json!({
            "pr_status": [
                {"serial": "CH-1", "visible": true, "pr_occupied": false, "pr_unsupported": true},
                {"serial": "DR-1", "visible": true, "pr_occupied": false, "pr_unsupported": false}
            ]
        });
        assert_eq!(format_pr_summary(&unsupported), "unsupported");

        let probe_err = json!({
            "pr_status": [
                {"serial": "CH-1", "visible": true, "pr_occupied": false, "pr_unsupported": false, "error": "SCSI error"},
                {"serial": "DR-1", "visible": true, "pr_occupied": false, "pr_unsupported": true}
            ]
        });
        assert_eq!(format_pr_summary(&probe_err), "error");

        let occupied = json!({
            "pr_status": [
                {"serial": "CH-1", "visible": true, "pr_occupied": false, "pr_unsupported": true},
                {"serial": "DR-1", "visible": true, "pr_occupied": true, "pr_unsupported": false}
            ]
        });
        assert_eq!(format_pr_summary(&occupied), "occupied(DR-1)");

        let empty = json!({"pr_status": []});
        assert_eq!(format_pr_summary(&empty), "unknown");
    }
}
