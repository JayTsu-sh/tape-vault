use super::*;
use crate::library_release::{PreparedLibraryRelease, ReleaseBasis, ReleasePreview};
use serde_json::json;

impl PreparedLibraryRelease {
    pub fn save_new(&self, path: &Path) -> Result<()> {
        self.validate().map_err(invalid)?;
        lifecycle_checkpoint::save_new(path, self, 2 << 20)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let value: Self = lifecycle_checkpoint::load(path, 2 << 20)?;
        value.validate().map_err(invalid)?;
        Ok(value)
    }
}

impl FdbClient {
    /// 重试已登记的旧式交还。新交还须预览并调用 submit_library_release。
    pub fn release_library(
        &self,
        library: &str,
        namespace: Uuid,
        operation: Uuid,
    ) -> Result<Value> {
        self.library_handoff_request(library, namespace, operation, Some(None), None)?
            .ok_or_else(|| ClientError::Verification("交还请求缺少回执".into()))
    }

    /// 外部应用停止使用设备后，引用当前交还回执重新加载整座带库。
    pub fn acquire_library(
        &self,
        library: &str,
        namespace: Uuid,
        operation: Uuid,
        release: Uuid,
    ) -> Result<Value> {
        if release.is_nil() || release == operation {
            return Err(invalid("加载须引用不同的有效交还回执 ID"));
        }
        self.library_handoff_request(library, namespace, operation, Some(Some(release)), None)?
            .ok_or_else(|| ClientError::Verification("加载请求缺少回执".into()))
    }

    pub fn library_handoff_status(
        &self,
        library: &str,
        namespace: Uuid,
        operation: Uuid,
    ) -> Result<Option<Value>> {
        self.library_handoff_request(library, namespace, operation, None, None)
    }

    /// Preview the current catalog generation and the impact on cross-library replica pools.
    pub fn preview_library_release(&self, serial: &str) -> Result<ReleasePreview> {
        crate::library::validate_physical_serial(serial).map_err(invalid)?;
        let value = management::parsed(
            self.retry_request(
                "GET",
                &format!("{}/library/release-preview", management::base(serial)?),
                None,
                &[],
            )?,
            &[200],
        )?;
        let preview: ReleasePreview = serde_json::from_value(value)
            .map_err(|_| ClientError::Verification("交还预览无效".into()))?;
        if preview.serial != serial {
            return Err(ClientError::Verification("交还预览的带库序列号不符".into()));
        }
        Ok(preview)
    }

    /// Submit the confirmed preview with the original operation UUID.
    pub fn submit_library_release(&self, prepared: &PreparedLibraryRelease) -> Result<Value> {
        prepared.validate().map_err(invalid)?;
        let preview = &prepared.preview;
        let mut value = self
            .library_handoff_request(
                &preview.serial,
                preview.basis.namespace,
                prepared.operation,
                Some(None),
                Some(&preview.basis),
            )?
            .ok_or_else(|| ClientError::Verification("交还请求缺少回执".into()))?;
        let id = crate::library_task_id::LibraryTaskId {
            serial: preview.serial.clone(),
            namespace: preview.basis.namespace,
            operation: Some(prepared.operation),
        };
        if value.get("task_id").is_some() && value["task_id"] != id.to_string() {
            return Err(ClientError::Verification(
                "交还回执任务号与原请求不符".into(),
            ));
        }
        value["task_id"] = json!(id.to_string());
        value["kind"] = json!("library-release");
        Ok(value)
    }

    fn library_handoff_request(
        &self,
        library: &str,
        namespace: Uuid,
        operation: Uuid,
        change: Option<Option<Uuid>>,
        preview: Option<&ReleaseBasis>,
    ) -> Result<Option<Value>> {
        if namespace.is_nil() || operation.is_nil() {
            return Err(invalid("带库 namespace 和操作 ID 不能为零"));
        }
        let base = management::base(library)?;
        let path = format!("{base}/library/handoffs/{operation}");
        let body = change.map(|release| match release {
            None if preview.is_some() => json!({"action":"release","preview":preview}).to_string(),
            None => json!({"action": "release"}).to_string(),
            Some(release) => json!({"action": "acquire", "release": release}).to_string(),
        });
        let ns = namespace.to_string();
        let headers = [
            ("x-tapers-catalog-namespace", ns.as_str()),
            ("Content-Type", "application/json"),
        ];
        let response = if let Some(body) = body {
            match self.writer_request("PUT", &path, Some(body.as_bytes()), &headers) {
                Err(e @ ClientError::Indeterminate(_)) if preview.is_none() => {
                    match self.retry_request("GET", &path, None, &headers) {
                        Ok(r) if matches!(r.status, 200 | 202) => r,
                        _ => return Err(e),
                    }
                }
                other => other?,
            }
        } else {
            self.retry_request("GET", &path, None, &headers)?
        };
        if response.status == 404 && change.is_none() {
            return Ok(None);
        }
        if !matches!(response.status, 200 | 202) {
            return Err(rejected(response));
        }
        let value = response.json();
        verify_handoff_receipt(&value, library, namespace, operation)?;
        if change.is_some_and(|release| value["release"] != json!(release)) {
            return Err(ClientError::Verification(
                "带库交还或加载回执与原请求不符".into(),
            ));
        }
        Ok(Some(value))
    }
}

pub(super) fn verify_handoff_receipt(
    value: &Value,
    library: &str,
    namespace: Uuid,
    operation: Uuid,
) -> Result<()> {
    if value["library_serial"] != library
        || value["namespace"] != namespace.to_string()
        || value["operation"] != operation.to_string()
        || !matches!(
            value["phase"].as_str(),
            Some("releasing" | "released" | "loading" | "blocked" | "online" | "failed")
        )
    {
        return Err(ClientError::Verification(
            "带库交还或加载回执与原请求不符".into(),
        ));
    }
    Ok(())
}
