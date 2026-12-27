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
        let response = self.read_library_tasks("/admin/library-tasks")?;
        if unavailable(&response) {
            return Ok(None);
        }
        let value = management::parsed(response, &[200])?;
        value["libraries"]
            .as_array()
            .ok_or_else(|| invalid("生命周期带库清单无效"))?
            .iter()
            .map(|row| {
                let serial = row.as_str().ok_or_else(|| invalid("带库序列号缺失"))?;
                crate::library::validate_physical_serial(serial).map_err(invalid)?;
                Ok(serial.to_owned())
            })
            .collect::<Result<Vec<_>>>()
            .map(Some)
    }

    pub fn library_task_page(&self, serial: &str, after: Option<&str>) -> Result<Option<Value>> {
        crate::library::validate_physical_serial(serial).map_err(invalid)?;
        let mut route = format!("/admin/libraries/{serial}/lifecycle-tasks");
        if let Some(after) = after {
            route.push_str("?after=");
            route.push_str(&encode_query(after));
        }
        let response = self.read_library_tasks(&route)?;
        if unavailable(&response) || missing(&response) {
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
