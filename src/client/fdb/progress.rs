//! Recovery decisions for a prepared native upload. No polling or writes.
use super::*;

/// Whole-file status. The first two variants never certify a partial prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UploadProgress {
    /// No physical attempt at the read version. Retry only this identity.
    Ready,
    /// A physical attempt exists, including a receipt awaiting publication.
    Pending,
    /// An older endpoint supplied no physical attempt information.
    LegacyUnconfirmed,
    Committed {
        version: u64,
        confirmed_bytes: u64,
    },
}

impl FdbClient {
    pub fn upload_progress(&self, request: &PreparedUpload) -> Result<UploadProgress> {
        self.require_upload_scope(request.value["logical_library"].as_str())?;
        let response =
            self.retry_request("GET", &request.route("uploads"), None, &request.headers())?;
        if !matches!(response.status, 200 | 202) {
            return Err(rejected(response));
        }
        parse_progress(request, response.status, &response.json())
    }
}

fn parse_progress(request: &PreparedUpload, status: u16, value: &Value) -> Result<UploadProgress> {
    let identity = request.identity();
    let size = identity["size"].as_u64().expect("validated upload");
    let invalid = || ClientError::Verification("原上传进度与请求身份或提交状态不一致".into());
    let committed = match (status, value["status"].as_str(), value.get("version")) {
        (200, Some("committed"), Some(version))
            if version.as_u64() == Some(identity["previous"].as_u64().unwrap_or(0) + 1) =>
        {
            Some(version.as_u64().unwrap())
        }
        (202, Some("unconfirmed"), None) => None,
        _ => return Err(invalid()),
    };
    let result = committed.map(|version| UploadProgress::Committed {
        version,
        confirmed_bytes: size,
    });
    if [
        "mode",
        "phase",
        "operation",
        "epoch",
        "size",
        "retry_allowed",
        "confirmed_bytes",
    ]
    .iter()
    .all(|k| value.get(*k).is_none())
    {
        return Ok(result.unwrap_or(UploadProgress::LegacyUnconfirmed));
    }
    if value["mode"] != "whole-v1"
        || ["operation", "epoch", "size"]
            .iter()
            .any(|k| value[*k] != identity[*k])
    {
        return Err(invalid());
    }
    match (
        result,
        value["phase"].as_str(),
        value["retry_allowed"].as_bool(),
        value["confirmed_bytes"].as_u64(),
    ) {
        (Some(result), Some("published"), Some(false), Some(bytes)) if bytes == size => Ok(result),
        (None, Some("ready"), Some(true), Some(0)) => Ok(UploadProgress::Ready),
        (None, Some("pending"), Some(false), Some(0)) => Ok(UploadProgress::Pending),
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn pending_attempt_keeps_the_journal_without_resending() {
        use super::super::tests::{response, server};
        use std::fs;
        let root = std::env::temp_dir().join(format!("pending-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let source = root.join("source");
        let state = root.join("request");
        fs::write(&source, b"abc").unwrap();
        let request = super::super::upload_tests::request();
        request.save_fixture(&state, &source).unwrap();
        let id = request.identity();
        let body = json!({"status":"unconfirmed","mode":"whole-v1","phase":"pending",
          "operation":id["operation"],"epoch":id["epoch"],"size":3,"retry_allowed":false,"confirmed_bytes":0});
        let (address, handle) = server(response(202, &body.to_string()), Duration::ZERO);
        let client = FdbClient::new([address]).unwrap();
        assert!(
            matches!(client.upload_saved(&state),Err(ClientError::Indeterminate(reason)) if reason.contains("未重传正文"))
        );
        assert!(handle.join().unwrap().starts_with(b"GET "));
        assert_eq!(fs::read(state.join("payload")).unwrap(), b"abc");
        assert!(state.join("request.json").is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn progress_never_treats_missing_or_mixed_evidence_as_ready() {
        let request = super::super::upload_tests::request();
        let id = request.identity();
        let mut v = json!({"status":"unconfirmed"});
        assert_eq!(
            parse_progress(&request, 202, &v).unwrap(),
            UploadProgress::LegacyUnconfirmed
        );
        v["mode"] = json!("whole-v1");
        assert!(parse_progress(&request, 202, &v).is_err());
        for k in ["operation", "epoch", "size"] {
            v[k] = id[k].clone();
        }
        v["phase"] = json!("pending");
        v["retry_allowed"] = json!(false);
        v["confirmed_bytes"] = json!(0);
        assert_eq!(
            parse_progress(&request, 202, &v).unwrap(),
            UploadProgress::Pending
        );
        v["retry_allowed"] = json!(true);
        assert!(parse_progress(&request, 202, &v).is_err());
        v["phase"] = json!("ready");
        assert_eq!(
            parse_progress(&request, 202, &v).unwrap(),
            UploadProgress::Ready
        );
        for (k, x) in [
            ("size", json!(0)),
            ("epoch", json!(2)),
            ("operation", json!(Uuid::new_v4())),
            ("confirmed_bytes", json!(1)),
            ("mode", json!("range")),
        ] {
            let mut bad = v.clone();
            bad[k] = x;
            assert!(parse_progress(&request, 202, &bad).is_err());
        }
        v["phase"] = json!("published");
        v["version"] = json!(1);
        v["status"] = json!("committed");
        v["retry_allowed"] = json!(false);
        assert!(parse_progress(&request, 200, &v).is_err());
        v["confirmed_bytes"] = json!(3);
        assert_eq!(
            parse_progress(&request, 200, &v).unwrap(),
            UploadProgress::Committed {
                version: 1,
                confirmed_bytes: 3
            }
        );
    }
}
