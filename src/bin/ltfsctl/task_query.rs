use serde_json::{Value, json};
use tape_rs::client::{Client, fdb::FdbClient};
use tape_rs::management_task_id::ManagementTaskId;

pub(super) fn list(
    client: &FdbClient,
    cluster: &mut Client,
    library: Option<&str>,
) -> Result<Value, Box<dyn std::error::Error>> {
    let (libraries, require_global) = match library {
        Some(serial) => (vec![serial.to_owned()], false),
        None => match client.library_task_libraries()? {
            Some(libraries) => (libraries, true),
            None => (
                cluster.libraries()?["items"]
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
                false,
            ),
        },
    };

    let mut items = Vec::new();
    for serial in libraries {
        let mut after = None;
        let mut management_namespace = None::<Value>;
        loop {
            let Some(mut page) =
                client.library_task_page(&serial, after.as_deref(), require_global)?
            else {
                if after.is_some() {
                    return Err("带库生命周期任务后续分页不可用".into());
                }
                // Older endpoints do not supply lifecycle receipts.
                break;
            };
            let current = page["management_namespace"].take();
            if management_namespace
                .as_ref()
                .is_some_and(|original| original != &current)
            {
                return Err("任务分页期间管理目录已变化，请重试查询".into());
            }
            management_namespace = Some(current);
            items.append(page["items"].as_array_mut().ok_or("生命周期任务清单无效")?);
            let Some(next) = page["next"].as_str() else {
                break;
            };
            if after.as_deref() == Some(next) || next.is_empty() {
                return Err("生命周期任务游标未推进".into());
            }
            after = Some(next.to_owned());
        }
        if management_namespace.as_ref().is_some_and(Value::is_null) {
            continue;
        }
        let context = client.management_context(&serial)?;
        let namespace = context["namespace"].as_str().ok_or("namespace缺失")?;
        if management_namespace
            .as_ref()
            .is_some_and(|original| original != namespace)
        {
            return Err("普通任务查询的管理目录已变化，请重试查询".into());
        }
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
