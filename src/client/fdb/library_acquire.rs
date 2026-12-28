use super::*;
use crate::library_acquire::{AcquireTarget, PreparedLibraryAcquire};

fn route(serial: &str) -> Result<String> {
    crate::library::validate_physical_serial(serial).map_err(invalid)?;
    Ok(format!("/admin/libraries/{serial}/acquisition"))
}

fn unsupported(response: &Response) -> bool {
    response.status == 404 && response.body.is_empty()
}

fn refused_before_dispatch(response: &Response) -> bool {
    response.status == 503
        && matches!(
            response.json()["error"].as_str(),
            Some("acquisition_writer_unavailable" | "discovery_busy")
        )
}

impl PreparedLibraryAcquire {
    pub fn save_new(&self, path: &Path) -> Result<()> {
        self.validate().map_err(invalid)?;
        lifecycle_checkpoint::save_new(path, self, 4096)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let value: Self = lifecycle_checkpoint::load(path, 4096)?;
        value.validate().map_err(invalid)?;
        Ok(value)
    }
}

impl FdbClient {
    pub fn prepare_library_acquire(
        &self,
        serial: &str,
        name: Option<String>,
        auto_resume: Option<bool>,
    ) -> Result<PreparedLibraryAcquire> {
        let response = self.retry_request_tracking(
            "GET",
            &route(serial)?,
            None,
            &[],
            |response| !unsupported(response),
            |_| false,
            || Ok(()),
        )?;
        let value = management::parsed(response, &[200])?;
        let target = serde_json::from_value(value)
            .map_err(|_| ClientError::Verification("取得准备回执无效".into()))?;
        let request = PreparedLibraryAcquire {
            serial: serial.to_owned(),
            operation: Uuid::new_v4(),
            target,
            name,
            auto_resume,
        };
        request.validate().map_err(invalid)?;
        Ok(request)
    }

    /// Submit the exact intent already durably written to the request file.
    pub fn submit_library_acquire(
        &self,
        request: &PreparedLibraryAcquire,
        path: &Path,
    ) -> Result<Value> {
        request.validate().map_err(invalid)?;
        let body = serde_json::to_vec(request).expect("取得意图可序列化");
        let indeterminate = || {
            ClientError::Indeterminate(format!(
                "带库取得结果未定，请使用原请求文件 {} 重试",
                path.display()
            ))
        };
        let possibly_dispatched = std::cell::Cell::new(false);
        let response = self.retry_request_tracking(
            "PUT",
            &route(&request.serial)?,
            Some(&body),
            &[("Content-Type", "application/json")],
            |response| !unsupported(response),
            |response| {
                if !refused_before_dispatch(response) {
                    possibly_dispatched.set(true);
                }
                true
            },
            || Err(indeterminate()),
        );
        let response = match response {
            Ok(response) if response.status < 500 && response.status != 408 => response,
            Ok(response) if refused_before_dispatch(&response) && !possibly_dispatched.get() => {
                return Err(rejected(response));
            }
            Ok(_)
            | Err(ClientError::NoLeader(_) | ClientError::Io(_) | ClientError::Indeterminate(_)) => {
                return Err(indeterminate());
            }
            Err(error) => return Err(error),
        };
        let value = management::parsed(response, &[200, 202])?;
        if let Some(id) = request.task_id() {
            library_tasks::verify_task(&value, &id)?;
            if let AcquireTarget::Released { release, .. } | AcquireTarget::Loading { release, .. } =
                request.target
                && value["release"] != release.to_string()
            {
                return Err(ClientError::Verification(
                    "取得回执的原交还 UUID 不符".into(),
                ));
            }
        } else if let AcquireTarget::Online { namespace, .. } = request.target
            && (value["status"] != "already_online"
                || value["namespace"] != namespace.to_string()
                || value["library_serial"] != request.serial)
        {
            return Err(ClientError::Verification(
                "带库在线回执与准备结果不符".into(),
            ));
        }
        Ok(value)
    }
}
