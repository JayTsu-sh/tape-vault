//! 物理带库在线纳管客户端。
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::*;

/// 首次纳管可选参数。后续提交省略的字段沿用 FDB 已保存的原值。
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryOnboardOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changer_target_port: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_resume: Option<bool>,
}

pub(super) fn validate_changer_serial(serial: &str) -> Result<()> {
    crate::library::validate_physical_serial(serial).map_err(invalid)
}

fn onboard_path(serial: &str) -> Result<String> {
    validate_changer_serial(serial)?;
    Ok(format!("/admin/libraries/{serial}/onboarding"))
}

pub(super) fn verify_onboard_receipt(
    value: &Value,
    serial: &str,
    options: &LibraryOnboardOptions,
) -> Result<()> {
    let namespace = value["namespace"]
        .as_str()
        .and_then(|raw| Uuid::parse_str(raw).ok().filter(|id| id.to_string() == raw))
        .filter(|id| !id.is_nil());
    if value["changer_serial"].as_str() != Some(serial) || namespace.is_none() {
        return Err(ClientError::Verification(
            "纳管回执机械手序列号或目录 UUID 无效".into(),
        ));
    }
    if !matches!(
        value["phase"].as_str(),
        Some("onboarding" | "blocked" | "online")
    ) || value["auto_resume"].as_bool().is_none()
        || value["updated_at_millis"].as_u64().is_none()
    {
        return Err(ClientError::Verification(
            "纳管回执状态、续跑选项或驱动器范围无效".into(),
        ));
    }
    if value["phase"] == "blocked" && value["reason"].as_str().is_none_or(|r| r.trim().is_empty()) {
        return Err(ClientError::Verification("纳管阻塞回执缺少有效原因".into()));
    }
    let drives = serde_json::from_value::<Vec<String>>(value["drive_serials"].clone())
        .map_err(|_| ClientError::Verification("纳管回执驱动器范围无效".into()))?;
    crate::library::validate_onboard_scope(serial, &drives)
        .map_err(|reason| ClientError::Verification(reason.into()))?;
    for field in ["requested_changer_target_port", "changer_target_port"] {
        if let Some(raw) = value.get(field)
            && raw
                .as_str()
                .is_none_or(|port| crate::scsi::inquiry::normalize_fc_target_port(port).is_err())
        {
            return Err(ClientError::Verification(format!(
                "纳管回执 {field} 不是有效的 FC WWPN"
            )));
        }
    }
    if value.get("requested_changer_target_port").is_some()
        && value.get("changer_target_port").is_none()
    {
        return Err(ClientError::Verification(
            "纳管回执缺少生效 FC 目标端口".into(),
        ));
    }
    if let Some(raw) = value.get("name") {
        let name = raw
            .as_str()
            .ok_or_else(|| ClientError::Verification("纳管回执名称类型无效".into()))?;
        crate::library::validate_onboard_name(name)
            .map_err(|reason| ClientError::Verification(reason.into()))?;
    }
    if options
        .name
        .as_deref()
        .is_some_and(|name| value["name"].as_str() != Some(name))
        || options
            .changer_target_port
            .as_deref()
            .is_some_and(|port| value["requested_changer_target_port"].as_str() != Some(port))
        || options
            .auto_resume
            .is_some_and(|auto| value["auto_resume"].as_bool() != Some(auto))
    {
        return Err(ClientError::Verification(
            "纳管回执的已保存选项与显式请求不符".into(),
        ));
    }
    Ok(())
}

fn onboard_unavailable(response: &Response) -> bool {
    response.status == 503
        && matches!(
            response.json()["error"].as_str(),
            Some("catalog_unavailable" | "discovery_busy" | "onboard_indeterminate")
        )
}

impl FdbClient {
    /// 按机械手序列号首次提交或幂等接续。成功时返回当前纳管状态。
    pub fn onboard_library(
        &self,
        changer_serial: &str,
        mut options: LibraryOnboardOptions,
    ) -> Result<Value> {
        let path = onboard_path(changer_serial)?;
        if let Some(port) = &mut options.changer_target_port {
            *port = crate::scsi::inquiry::normalize_fc_target_port(port)
                .map_err(|_| invalid("changer_target_port 必须是有效的 FC WWPN"))?;
        }
        let body = serde_json::to_vec(&options).expect("纳管选项可序列化");
        let indeterminate = || {
            ClientError::Indeterminate(format!(
                "机械手 {changer_serial} 的纳管结果未定，可按原序列号查询或重试"
            ))
        };
        let submission = self.retry_request_tracking(
            "PUT",
            &path,
            Some(&body),
            &[("Content-Type", "application/json")],
            // An empty router 404 precedes handler dispatch. A protocol
            // response (including a structured 404) must not replay a PUT.
            |response| response.status != 404 || !response.body.is_empty(),
            |response| response.status == 503 && response.json()["error"] == "discovery_busy",
            || Err(indeterminate()),
        );
        // A second PUT can resume a manually blocked onboarding. Once the
        // first request may have reached admission, only query its serial.
        let response = match submission {
            Ok(response)
                if response.status == 503 && response.json()["error"] == "discovery_busy" =>
            {
                return Err(rejected(response));
            }
            Ok(response) if response.status < 500 && response.status != 408 => response,
            Err(ClientError::NoLeader(_)) => return Err(indeterminate()),
            Err(error) if !matches!(error, ClientError::Indeterminate(_) | ClientError::Io(_)) => {
                return Err(error);
            }
            _ => {
                let value = self
                    .onboard_library_status(changer_serial)
                    .ok()
                    .flatten()
                    .ok_or_else(indeterminate)?;
                verify_onboard_receipt(&value, changer_serial, &options)
                    .map_err(|_| indeterminate())?;
                return Ok(value);
            }
        };
        if !matches!(response.status, 200 | 202) {
            return Err(if (200..300).contains(&response.status) {
                ClientError::Verification("纳管提交响应码与协议不符".into())
            } else {
                rejected(response)
            });
        }
        let value = response.json();
        verify_onboard_receipt(&value, changer_serial, &options)?;
        if (response.status == 200) != (value["phase"] == "online") {
            return Err(ClientError::Verification("纳管提交响应码与状态不符".into()));
        }
        Ok(value)
    }

    /// 只读查询。仅明确的 onboard_not_found 回执表示查无记录。
    pub fn onboard_library_status(&self, changer_serial: &str) -> Result<Option<Value>> {
        let path = onboard_path(changer_serial)?;
        let missing = |response: &Response| {
            response.status == 404 && response.json()["error"] == "onboard_not_found"
        };
        let response = self.retry_request_tracking(
            "GET",
            &path,
            None,
            &[],
            |response| response.status != 404 || missing(response),
            onboard_unavailable,
            || Ok(()),
        )?;
        if missing(&response) {
            return Ok(None);
        }
        if response.status == 404 {
            return Err(ClientError::NoLeader(
                "端点未提供物理带库纳管状态接口".into(),
            ));
        }
        if response.status != 200 {
            return Err(if (200..300).contains(&response.status) {
                ClientError::Verification("纳管状态查询响应码与协议不符".into())
            } else {
                rejected(response)
            });
        }
        let value = response.json();
        verify_onboard_receipt(&value, changer_serial, &LibraryOnboardOptions::default())?;
        Ok(Some(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::fdb::tests::{response, server};

    fn receipt(serial: &str, phase: &str) -> String {
        serde_json::json!({
            "changer_serial": serial,
            "namespace": "953d5c7e-5685-44de-bafe-1ae538c6d9c2",
            "phase": phase,
            "auto_resume": false,
            "drive_serials": ["DRV-1"],
            "updated_at_millis": 5,
        })
        .to_string()
    }

    #[test]
    fn blocked_requires_reason_on_all_receipts() {
        for mode in 0..3 {
            for reason in [
                Value::Null,
                serde_json::json!("  "),
                serde_json::json!(false),
            ] {
                let mut body: Value = serde_json::from_str(&receipt("IBM-01", "blocked")).unwrap();
                if !reason.is_null() {
                    body["reason"] = reason;
                }
                let (peer, task) = server(
                    response(if mode == 1 { 202 } else { 200 }, &body.to_string()),
                    Duration::ZERO,
                );
                let mut endpoints = vec![peer];
                let first = (mode == 2).then(|| {
                    let (addr, t) = server(
                        response(202, &receipt("IBM-01", "onboarding")),
                        Duration::from_millis(300),
                    );
                    endpoints.insert(0, addr);
                    t
                });
                let client = FdbClient::new(endpoints)
                    .unwrap()
                    .with_timeouts(Duration::from_secs(2), Duration::from_millis(150));
                let result = if mode == 0 {
                    client.onboard_library_status("IBM-01")
                } else {
                    client
                        .onboard_library("IBM-01", Default::default())
                        .map(Some)
                };
                assert!(result.is_err(), "{mode} {result:?}");
                let method = if mode == 1 { "PUT" } else { "GET" };
                assert!(task.join().unwrap().starts_with(
                    format!("{method} /admin/libraries/IBM-01/onboarding ").as_bytes()
                ));
                if let Some(t) = first {
                    assert!(
                        t.join()
                            .unwrap()
                            .starts_with(b"PUT /admin/libraries/IBM-01/onboarding ")
                    );
                }
            }
        }
    }
    #[test]
    fn status_rejects_invalid_effective_port() {
        let mut body: Value = serde_json::from_str(&receipt("IBM-01", "online")).unwrap();
        body["requested_changer_target_port"] = serde_json::json!("0x5000a00000000001");
        body["changer_target_port"] = serde_json::json!(false);
        let (endpoint, task) = server(response(200, &body.to_string()), Duration::ZERO);
        let client = FdbClient::new([endpoint]).unwrap();
        assert!(matches!(
            client.onboard_library_status("IBM-01"),
            Err(ClientError::Verification(_))
        ));
        task.join().unwrap();
    }
    #[test]
    fn unspecified_name_still_requires_a_valid_receipt_name() {
        for name in [
            serde_json::json!(false),
            Value::Null,
            serde_json::json!(" "),
            serde_json::json!(" A"),
            serde_json::json!("A\nB"),
            serde_json::json!("中".repeat(43)),
        ] {
            let mut body: Value = serde_json::from_str(&receipt("IBM-01", "online")).unwrap();
            body["name"] = name;
            for method in ["GET", "PUT"] {
                let (endpoint, task) = server(response(200, &body.to_string()), Duration::ZERO);
                let client = FdbClient::new([endpoint]).unwrap();
                let result = if method == "GET" {
                    client.onboard_library_status("IBM-01")
                } else {
                    client
                        .onboard_library("IBM-01", Default::default())
                        .map(Some)
                };
                assert!(
                    matches!(result, Err(ClientError::Verification(_))),
                    "{body}"
                );
                assert!(task.join().unwrap().starts_with(method.as_bytes()));
            }
        }
    }

    #[test]
    fn indeterminate_put_cannot_recover_from_invalid_name() {
        let (first, first_task) = server(
            response(503, r#"{"error":"onboard_indeterminate"}"#),
            Duration::ZERO,
        );
        let mut body: Value = serde_json::from_str(&receipt("IBM-01", "online")).unwrap();
        body["name"] = serde_json::json!(false);
        let (peer, task) = server(response(200, &body.to_string()), Duration::ZERO);
        let client = FdbClient::new([first, peer]).unwrap();
        assert!(matches!(
            client.onboard_library("IBM-01", Default::default()),
            Err(ClientError::Indeterminate(_))
        ));
        first_task.join().unwrap();
        assert!(task.join().unwrap().starts_with(b"GET "));
    }

    #[test]
    fn missing_router_sends_put_to_next_owner() {
        let (a, first) = server(response(404, ""), Duration::ZERO);
        let (b, second) = server(response(200, &receipt("IBM-01", "online")), Duration::ZERO);
        let result = FdbClient::new([a, b])
            .unwrap()
            .onboard_library("IBM-01", Default::default());
        assert!(first.join().unwrap().starts_with(b"PUT "));
        assert!(second.join().unwrap().starts_with(b"PUT "));
        result.unwrap();
    }

    #[test]
    fn timeout_queries_same_serial_and_verifies_explicit_false_across_endpoints() {
        let (first, first_task) = server(
            response(202, &receipt("IBM-01", "onboarding")),
            Duration::from_millis(300),
        );
        let (peer, peer_task) = server(
            response(200, &receipt("IBM-01", "onboarding")),
            Duration::ZERO,
        );
        let receipt = FdbClient::new([first, peer])
            .unwrap()
            .with_timeouts(Duration::from_secs(2), Duration::from_millis(150))
            .onboard_library(
                "IBM-01",
                LibraryOnboardOptions {
                    auto_resume: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(receipt["phase"], "onboarding");
        let first = String::from_utf8(first_task.join().unwrap()).unwrap();
        let peer = String::from_utf8(peer_task.join().unwrap()).unwrap();
        assert!(first.starts_with("PUT /admin/libraries/IBM-01/onboarding HTTP/1.1"));
        assert!(first.ends_with(r#"{"auto_resume":false}"#));
        assert!(peer.starts_with("GET /admin/libraries/IBM-01/onboarding HTTP/1.1"));
    }

    #[test]
    fn status_rejects_a_receipt_for_a_different_library() {
        let (endpoint, task) = server(response(200, &receipt("OTHER", "online")), Duration::ZERO);
        let client = FdbClient::new([endpoint]).unwrap();
        assert!(matches!(
            client.onboard_library_status("IBM-01"),
            Err(ClientError::Verification(_))
        ));
        task.join().unwrap();
    }

    #[test]
    fn discover_skips_oversize_transient() {
        for healthy in [true, false] {
            let (large, a) = server(response(503, &"X".repeat(17000)), Duration::ZERO);
            let (other, b) = server(
                if healthy {
                    response(200, r#"{"candidates":[],"node_errors":[]}"#)
                } else {
                    response(503, r#"{"error":"discovery_busy"}"#)
                },
                Duration::ZERO,
            );
            let endpoints = if healthy {
                [large, other]
            } else {
                [other, large]
            };
            let result = FdbClient::new(endpoints)
                .unwrap()
                .with_timeouts(Duration::ZERO, Duration::from_secs(1))
                .discover_libraries();
            if healthy {
                result.unwrap();
            } else {
                assert!(
                    matches!(result,Err(ClientError::Rejected{status:503,body}) if body.contains("discovery_busy"))
                );
            }
            a.join().unwrap();
            b.join().unwrap();
        }
    }
    #[test]
    fn discover_busy_survives_missing_endpoint() {
        let (missing, a) = server(response(404, "{}"), Duration::ZERO);
        let (busy, b) = server(
            response(503, r#"{"error":"discovery_busy"}"#),
            Duration::ZERO,
        );
        let client = FdbClient::new([missing, busy])
            .unwrap()
            .with_timeouts(Duration::ZERO, Duration::from_secs(1));
        let result = client.discover_libraries();
        a.join().unwrap();
        b.join().unwrap();
        assert!(
            matches!(&result,Err(ClientError::Rejected{status:503,body}) if body.contains("discovery_busy")),
            "{result:?}"
        );
    }

    #[test]
    fn onboard_preserves_discovery_busy_and_omits_unspecified_options() {
        let (endpoint, task) = server(
            response(503, r#"{"error":"discovery_busy"}"#),
            Duration::ZERO,
        );
        let client = FdbClient::new([endpoint])
            .unwrap()
            .with_timeouts(Duration::ZERO, Duration::from_secs(1));
        assert!(matches!(
            client.onboard_library("IBM-01", LibraryOnboardOptions::default()),
            Err(ClientError::Rejected { status: 503, body }) if body.contains("discovery_busy")
        ));
        assert!(task.join().unwrap().ends_with(b"{}"));
    }

    #[test]
    fn preflight_conflict_on_peer_does_not_resolve_sent_request_after_timeout() {
        let (first, first_task) = server(
            response(202, &receipt("IBM-01", "onboarding")),
            Duration::from_millis(300),
        );
        let (peer, peer_task) = server(response(409, r#"{"error":"pr_occupied"}"#), Duration::ZERO);
        let client = FdbClient::new([first, peer])
            .unwrap()
            .with_timeouts(Duration::from_secs(2), Duration::from_millis(150));
        assert!(matches!(
            client.onboard_library("IBM-01", LibraryOnboardOptions::default()),
            Err(ClientError::Indeterminate(_))
        ));
        first_task.join().unwrap();
        assert!(
            peer_task
                .join()
                .unwrap()
                .starts_with(b"GET /admin/libraries/IBM-01/onboarding ")
        );
    }

    #[test]
    fn preflight_conflict_on_peer_cannot_override_indeterminate_admission() {
        let (first, first_task) = server(
            response(503, r#"{"error":"onboard_indeterminate"}"#),
            Duration::ZERO,
        );
        let (peer, peer_task) = server(response(409, r#"{"error":"pr_occupied"}"#), Duration::ZERO);
        let client = FdbClient::new([first, peer])
            .unwrap()
            .with_timeouts(Duration::from_secs(2), Duration::from_secs(1));
        assert!(matches!(
            client.onboard_library("IBM-01", LibraryOnboardOptions::default()),
            Err(ClientError::Indeterminate(_))
        ));
        first_task.join().unwrap();
        assert!(
            peer_task
                .join()
                .unwrap()
                .starts_with(b"GET /admin/libraries/IBM-01/onboarding ")
        );
    }

    #[test]
    fn onboard_without_ack_reports_indeterminate() {
        let (endpoint, task) = server(Vec::new(), Duration::ZERO);
        let client = FdbClient::new([endpoint])
            .unwrap()
            .with_timeouts(Duration::ZERO, Duration::from_secs(1));
        assert!(matches!(
            client.onboard_library("IBM-01", LibraryOnboardOptions::default()),
            Err(ClientError::Indeterminate(_))
        ));
        task.join().unwrap();
    }
}
