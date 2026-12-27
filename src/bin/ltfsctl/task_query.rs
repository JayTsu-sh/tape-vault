use serde_json::{Value, json};
use tape_rs::client::{Client, ClientError, fdb::FdbClient};
use tape_rs::management_task_id::ManagementTaskId;

pub(super) fn list(
    client: &FdbClient,
    cluster: &mut Client,
    library: Option<&str>,
) -> Result<Value, Box<dyn std::error::Error>> {
    let libraries = match library {
        Some(serial) => vec![serial.to_owned()],
        None => match client.library_task_libraries()? {
            Some(libraries) => libraries,
            None => cluster.libraries()?["items"]
                .as_array()
                .ok_or("带库列表无效")?
                .iter()
                .map(|row| {
                    row["library_serial"]
                        .as_str()
                        .map(str::to_owned)
                        .ok_or("带库序列号缺失")
                })
                .collect::<Result<Vec<_>, _>>()?,
        },
    };

    let mut items = Vec::new();
    for serial in libraries {
        let mut after = None;
        let mut active_management = true;
        let mut has_lifecycle_page = false;
        loop {
            let Some(mut page) = client.library_task_page(&serial, after.as_deref())? else {
                if after.is_some() {
                    return Err("带库生命周期任务后续分页不可用".into());
                }
                // Older endpoints do not supply lifecycle receipts.
                break;
            };
            has_lifecycle_page = true;
            active_management &= page["active_management"] == true;
            items.append(page["items"].as_array_mut().ok_or("生命周期任务清单无效")?);
            let Some(next) = page["next"].as_str() else {
                break;
            };
            if after.as_deref() == Some(next) || next.is_empty() {
                return Err("生命周期任务游标未推进".into());
            }
            after = Some(next.to_owned());
        }
        if !active_management {
            continue;
        }
        let context = match client.management_context(&serial) {
            Ok(context) => context,
            Err(ClientError::Rejected { status: 404, body })
                if has_lifecycle_page
                    && serde_json::from_str::<Value>(&body)
                        .is_ok_and(|row| row["error"] == "library_not_found") =>
            {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let namespace = context["namespace"].as_str().ok_or("namespace缺失")?;
        let mut after = None;
        loop {
            let mut page = client.management_page(&serial, namespace, after.as_deref())?;
            for row in page["items"].as_array_mut().ok_or("任务清单无效")? {
                row["task_id"] = json!(ManagementTaskId::from_receipt(row)?.to_string());
            }
            items.append(page["items"].as_array_mut().ok_or("任务清单无效")?);
            after = page["next"].as_str().map(str::to_owned);
            if after.is_none() {
                break;
            }
        }
    }
    Ok(json!({"version":1,"items":items}))
}
