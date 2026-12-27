use std::collections::{BTreeMap, BTreeSet};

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
    let occupied: Vec<_> = items
        .iter()
        .filter(|item| item["pr_occupied"].as_bool() == Some(true))
        .map(|item| {
            let serial = text(&item["serial"]);
            if item["holder_key"]
                .as_str()
                .is_some_and(|key| !key.is_empty())
            {
                let detail = match item["holder_type"].as_u64() {
                    Some(kind) => format!("reserved({serial},type={kind:#04x})"),
                    None => format!("reserved({serial})"),
                };
                (detail, false)
            } else if item["error"].is_null()
                && item["keys"].as_array().is_some_and(|keys| !keys.is_empty())
            {
                (format!("registered({serial})"), true)
            } else {
                (format!("occupied({serial})"), false)
            }
        })
        .collect();
    if !occupied.is_empty() {
        let status = if occupied
            .iter()
            .all(|(_, registration_only)| *registration_only)
        {
            "外部注册"
        } else {
            "外部占用"
        };
        let details: Vec<_> = occupied.into_iter().map(|(detail, _)| detail).collect();
        return format!("{status} {}", details.join(" "));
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

    let by_serial: BTreeMap<_, _> = candidates
        .iter()
        .filter_map(|candidate| Some((candidate["changer_serial"].as_str()?, candidate)))
        .collect();
    let mut shown = BTreeSet::new();
    let mut rows = Vec::new();
    for visible in value["visible_changers"].as_array().into_iter().flatten() {
        let serial = visible["changer_serial"].as_str();
        shown.extend(serial);
        let candidate = serial.and_then(|serial| by_serial.get(serial).copied());
        rows.push(discovery_row(visible, candidate, Some(visible)));
    }
    rows.extend(
        candidates
            .iter()
            .filter(|candidate| {
                !candidate["changer_serial"]
                    .as_str()
                    .is_some_and(|serial| shown.contains(serial))
            })
            .map(|candidate| discovery_row(candidate, Some(candidate), None)),
    );

    print!(
        "{}",
        super::table::render(
            [
                "Changer serial",
                "Vendor/Product",
                "Drives",
                "Nodes",
                "Paths",
                "FC target ports",
                "PR_STATUS",
                "Status",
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

fn discovery_row(
    identity: &Value,
    candidate: Option<&Value>,
    visible: Option<&Value>,
) -> [String; 9] {
    let model_field = |key: &str| {
        candidate
            .and_then(|row| row[key].as_str())
            .filter(|text| !text.trim().is_empty())
            .or_else(|| identity[key].as_str())
            .unwrap_or("")
    };
    let vendor_product = format!("{} {}", model_field("vendor"), model_field("product"));
    let mut paths = Vec::new();
    let mut ports: BTreeSet<_> = candidate
        .and_then(|row| row["changer_target_ports"].as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if let Some(nodes) = visible.and_then(|visible| visible["paths"].as_object()) {
        for (node, devices) in nodes {
            for device in devices.as_array().into_iter().flatten() {
                let port = device["fc_target_port"].as_str();
                ports.extend(port);
                let sg = text(&device["device_path"]);
                let path = match (port, device["lun"].as_u64()) {
                    (Some(port), Some(lun)) => format!("{node}:{sg} [{port}/{lun}]"),
                    (_, Some(lun)) => format!("{node}:{sg} [LUN {lun}]"),
                    _ => format!("{node}:{sg}"),
                };
                paths.push(path);
            }
        }
    }
    let managed = visible.and_then(|visible| visible["managed"].as_bool());
    let status = match (
        managed,
        candidate.and_then(|candidate| candidate["eligible"].as_bool()),
    ) {
        (Some(true), _) => "已纳管",
        (_, Some(true)) => "可纳管",
        (_, Some(false)) => "纳管受阻",
        (Some(false), None) => "未纳管，待验证",
        (None, None) => "纳管状态未知，待验证",
    };
    let field = |format: fn(&Value) -> String| candidate.map(format).unwrap_or_else(|| "-".into());
    [
        identity["changer_serial"]
            .as_str()
            .map_or_else(|| "未知".into(), |_| text(&identity["changer_serial"])),
        if vendor_product.trim().is_empty() {
            "-".into()
        } else {
            text(&Value::String(vendor_product.trim().to_owned()))
        },
        field(|row| join_strings(&row["drive_serials"])),
        field(format_nodes_summary),
        if paths.is_empty() {
            "-".into()
        } else {
            paths.join(" ")
        },
        if ports.is_empty() {
            "-".into()
        } else {
            ports.into_iter().collect::<Vec<_>>().join(",")
        },
        match (managed, candidate) {
            (Some(true), _) => "已纳管".into(),
            (_, None) if visible.is_some() => "unknown".into(),
            _ => field(format_pr_summary),
        },
        status.into(),
        if visible.is_some_and(|visible| visible["serial_conflict"].as_bool() == Some(true)) {
            "序列号观测冲突".into()
        } else {
            field(format_blocking_reasons)
        },
    ]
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
    fn discover_pr_summary_reports_holder_type_separately_from_registered_keys() {
        let row = json!({
            "pr_status": [
                {"serial": "QUANTUMFQR2533001_LLA", "pr_occupied": true,
                 "holder_key": "0x0000000000000001", "holder_type": 3,
                 "keys": ["0x0000000000000001"]},
                {"serial": "C4431F5000", "pr_occupied": true,
                 "keys": ["0x0000000000000002"]}
            ]
        });
        assert_eq!(
            format_pr_summary(&row),
            "外部占用 reserved(QUANTUMFQR2533001_LLA,type=0x03) registered(C4431F5000)"
        );
        let registration_only = json!({"pr_status": [row["pr_status"][1]]});
        assert_eq!(
            format_pr_summary(&registration_only),
            "外部注册 registered(C4431F5000)"
        );
    }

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
        assert_eq!(format_pr_summary(&occupied), "外部占用 occupied(DR-1)");

        let empty = json!({"pr_status": []});
        assert_eq!(format_pr_summary(&empty), "unknown");
    }
}
