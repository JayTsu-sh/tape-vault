use super::*;
use crate::library_task_id::LibraryTaskId;

fn unavailable(response: &Response) -> bool {
    response.status == 404
        && (response.body.is_empty()
            || response.json()["error"] == "library_task_scope_unavailable")
}

fn missing(response: &Response) -> bool {
    response.status == 404 && response.json()["error"] == "library_task_not_found"
}

pub(super) fn verify_task(value: &Value, id: &LibraryTaskId) -> Result<()> {
    let kind = match id.operation {
        Some(operation) => {
            library_handoff::verify_handoff_receipt(value, &id.serial, id.namespace, operation)?;
            match value.get("release") {
                Some(Value::Null) => "library-release",
                Some(Value::String(raw))
                    if Uuid::parse_str(raw).is_ok_and(|release| {
                        !release.is_nil() && release != operation && release.to_string() == *raw
                    }) =>
                {
                    "library-acquire"
                }
                _ => return Err(ClientError::Verification("原交还任务标识无效".into())),
            }
        }
        None => {
            library_onboard::verify_onboard_receipt(
                value,
                &id.serial,
                &LibraryOnboardOptions::default(),
            )?;
            "library-onboard"
        }
    };
    if value["task_id"] != id.to_string()
        || value["kind"] != kind
        || value["namespace"] != id.namespace.to_string()
    {
        return Err(ClientError::Verification(
            "带库生命周期任务回执与原请求不符".into(),
        ));
    }
    Ok(())
}

impl FdbClient {
    pub fn library_task(&self, id: &LibraryTaskId) -> Result<Option<Value>> {
        crate::library::validate_physical_serial(&id.serial).map_err(invalid)?;
        if id.namespace.is_nil() || id.operation.is_some_and(|operation| operation.is_nil()) {
            return Err(invalid("带库生命周期任务号无效"));
        }
        let response = self.read_library_tasks(&format!("/admin/library-tasks/{id}"))?;
        if missing(&response) {
            return Ok(None);
        }
        let value = management::parsed(response, &[200])?;
        verify_task(&value, id)?;
        Ok(Some(value))
    }

    pub fn library_task_libraries(&self) -> Result<Option<Vec<String>>> {
        let mut serials: Vec<String> = Vec::new();
        let mut after = None::<String>;
        loop {
            let suffix = after
                .as_ref()
                .map(|serial| format!("?after={}", encode_query(serial)))
                .unwrap_or_default();
            let response = self.read_library_tasks(&format!("/admin/library-tasks{suffix}"))?;
            if unavailable(&response) && after.is_none() {
                return Ok(None);
            }
            let value = management::parsed(response, &[200])?;
            if value["version"] != 1 {
                return Err(invalid("生命周期带库清单版本无效"));
            }
            for row in value["libraries"]
                .as_array()
                .ok_or_else(|| invalid("生命周期带库清单无效"))?
            {
                let serial = row.as_str().ok_or_else(|| invalid("带库序列号缺失"))?;
                crate::library::validate_physical_serial(serial).map_err(invalid)?;
                if serials
                    .last()
                    .is_some_and(|previous| previous.as_str() >= serial)
                {
                    return Err(invalid("生命周期带库清单游标未推进"));
                }
                serials.push(serial.to_owned());
            }
            match value.get("next") {
                None | Some(Value::Null) => return Ok(Some(serials)),
                Some(Value::String(next))
                    if serials.last() == Some(next) && after.as_ref() != Some(next) =>
                {
                    after = Some(next.clone());
                }
                _ => return Err(invalid("生命周期带库清单游标无效")),
            }
        }
    }

    pub fn library_task_page(
        &self,
        serial: &str,
        after: Option<&str>,
        require_global: bool,
    ) -> Result<Option<Value>> {
        crate::library::validate_physical_serial(serial).map_err(invalid)?;
        let route = format!("/admin/libraries/{serial}/lifecycle-tasks");
        let response = match after {
            Some(after) => {
                self.read_library_tasks(&format!("{route}?after={}", encode_query(after)))?
            }
            None => {
                let global = self.read_library_tasks(&format!("{route}?scope=global"))?;
                if unavailable(&global) && !require_global {
                    self.read_library_tasks(&route)?
                } else {
                    global
                }
            }
        };
        if unavailable(&response) || missing(&response) {
            if require_global {
                return Err(ClientError::Verification(
                    "无法继续读取全局带库生命周期任务".into(),
                ));
            }
            return Ok(None);
        }
        let value = management::parsed(response, &[200])?;
        if value["version"] != 1
            || value["library_serial"] != serial
            || !value["active_management"].is_boolean()
            || !matches!(value.get("next"), Some(Value::Null | Value::String(_)))
        {
            return Err(ClientError::Verification(
                "带库生命周期任务分页回执无效".into(),
            ));
        }
        let namespace = match value.get("management_namespace") {
            Some(Value::Null) => None,
            Some(Value::String(text)) => {
                let ns = Uuid::parse_str(text).map_err(|_| invalid("管理目录 UUID 无效"))?;
                if ns.is_nil() || ns.to_string() != *text {
                    return Err(invalid("管理目录 UUID 无效"));
                }
                Some(ns)
            }
            _ => return Err(invalid("生命周期分页缺少管理目录")),
        };
        if value["active_management"] != namespace.is_some() {
            return Err(invalid("生命周期分页的管理目录与活动状态冲突"));
        }
        for row in value["items"]
            .as_array()
            .ok_or_else(|| invalid("带库生命周期任务清单无效"))?
        {
            let id = row["task_id"]
                .as_str()
                .ok_or_else(|| invalid("生命周期任务号缺失"))?
                .parse::<LibraryTaskId>()
                .map_err(invalid)?;
            if id.serial != serial {
                return Err(ClientError::Verification(
                    "带库生命周期任务不属于所请求的带库".into(),
                ));
            }
            verify_task(row, &id)?;
        }
        Ok(Some(value))
    }

    fn read_library_tasks(&self, route: &str) -> Result<Response> {
        self.retry_request_tracking(
            "GET",
            route,
            None,
            &[],
            |response| !unavailable(response),
            |_| false,
            || Ok(()),
        )
    }
}
