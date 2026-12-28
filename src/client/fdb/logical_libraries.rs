use super::*;
use crate::logical_library::{
    ChangeLogicalLibrary, CreateLogicalLibrary, MAX_REQUEST_BYTES, valid_name,
};

const NAMESPACE: &str = "x-tapers-catalog-namespace";

fn base(library: &str, namespace: Uuid) -> Result<String> {
    if namespace.is_nil() {
        return Err(invalid("逻辑带库操作需要非零 namespace UUID"));
    }
    Ok(format!("{}/logical-libraries", management::base(library)?))
}

fn verify_scope(value: &Value, library: &str, namespace: Uuid) -> Result<()> {
    reading::check_scope(value, library)?;
    if value["version"] != 1 || value["namespace"] != namespace.to_string() {
        return Err(ClientError::Verification(
            "逻辑带库应答版本或 namespace 无效".into(),
        ));
    }
    Ok(())
}

fn verify_definition(value: &Value) -> Result<CreateLogicalLibrary> {
    let bad = || ClientError::Verification("逻辑带库定义应答无效".into());
    let mut record = value.clone();
    if record
        .as_object_mut()
        .and_then(|v| v.remove("revision"))
        .and_then(|v| v.as_u64())
        .is_none_or(|revision| revision == 0)
    {
        return Err(bad());
    }
    let result: CreateLogicalLibrary = serde_json::from_value(record).map_err(|_| bad())?;
    let mut normalized = result.clone();
    normalized.normalize_stored().map_err(|_| bad())?;
    if normalized != result {
        return Err(bad());
    }
    Ok(result)
}

fn verify_change(value: &Value, id: Uuid, operation: Uuid) -> Result<CreateLogicalLibrary> {
    let record = verify_definition(&value["logical_library"])?;
    if record.id != id
        || value["operation"] != operation.to_string()
        || value["deleted"].as_bool().is_none()
        || !value["fingerprint"].as_str().is_some_and(|digest| {
            digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())
        })
    {
        return Err(ClientError::Verification("逻辑带库变更回执身份无效".into()));
    }
    Ok(record)
}

impl FdbClient {
    pub fn change_logical_library(
        &self,
        library: &str,
        namespace: Uuid,
        id: Uuid,
        mut change: ChangeLogicalLibrary,
    ) -> Result<Value> {
        let next_revision = change
            .revision
            .checked_add(1)
            .filter(|_| change.revision != 0)
            .ok_or_else(|| invalid("逻辑带库修订号无效或已耗尽"))?;
        if id.is_nil() || change.version != 1 || change.operation.is_nil() {
            return Err(invalid("逻辑带库变更版本或身份无效"));
        }
        if let Some(replacement) = &mut change.replacement {
            let mut record = CreateLogicalLibrary {
                id,
                version: 1,
                name: replacement.name.clone(),
                resources: replacement.resources.clone(),
            };
            record.normalize().map_err(invalid)?;
            replacement.resources = record.resources;
        }
        let path = format!("{}/{}", base(library, namespace)?, id);
        let body = serde_json::to_vec(&change).map_err(|_| invalid("逻辑带库变更无法编码"))?;
        let deleting = change.replacement.is_none();
        let method = if deleting { "DELETE" } else { "PATCH" };
        let response = self
            .catalog_write(
                method,
                &path,
                &body,
                &[
                    ("Content-Type", "application/json"),
                    (NAMESPACE, &namespace.to_string()),
                ],
                &format!("{path}/changes/{}", change.operation),
            )
            .map_err(|error| match error {
                ClientError::NoLeader(_) => ClientError::Indeterminate(format!(
                    "逻辑带库变更结果未定：{}；请查询原操作",
                    change.operation
                )),
                _ => error,
            })?;
        let value = management::parsed(response, &[200])?;
        verify_scope(&value, library, namespace)?;
        let record = verify_change(&value, id, change.operation)?;
        if value["logical_library"]["revision"] != next_revision
            || value["deleted"] != deleting
            || change.replacement.is_some_and(|replacement| {
                record.name != replacement.name || record.resources != replacement.resources
            })
        {
            return Err(ClientError::Verification(
                "逻辑带库变更回执与原请求不符".into(),
            ));
        }
        Ok(value)
    }

    pub fn logical_library_change_status(
        &self,
        library: &str,
        namespace: Uuid,
        id: Uuid,
        operation: Uuid,
    ) -> Result<Value> {
        if id.is_nil() || operation.is_nil() {
            return Err(invalid("查询逻辑带库变更时须提供非零 UUID"));
        }
        let path = format!("{}/{id}/changes/{operation}", base(library, namespace)?);
        let value = management::parsed(
            self.retry_request("GET", &path, None, &[(NAMESPACE, &namespace.to_string())])?,
            &[200],
        )?;
        verify_scope(&value, library, namespace)?;
        verify_change(&value, id, operation)?;
        Ok(value)
    }

    /// Keep the original request UUID and resource selection for retries.
    pub fn create_logical_library(
        &self,
        library: &str,
        namespace: Uuid,
        request: &CreateLogicalLibrary,
    ) -> Result<Value> {
        let path = base(library, namespace)?;
        let mut request = request.clone();
        request.normalize().map_err(invalid)?;
        let body = serde_json::to_vec(&request).map_err(|_| invalid("逻辑带库请求无法编码"))?;
        if body.len() > MAX_REQUEST_BYTES {
            return Err(invalid("逻辑带库请求超过大小上限"));
        }
        let response = self
            .catalog_write(
                "POST",
                &path,
                &body,
                &[
                    ("Content-Type", "application/json"),
                    (NAMESPACE, &namespace.to_string()),
                ],
                &format!("{path}/{}", request.id),
            )
            .map_err(|error| match error {
                ClientError::NoLeader(_) => ClientError::Indeterminate(format!(
                    "创建逻辑带库结果未定：{}；保留原参数并按该 UUID 查询或重试",
                    request.id
                )),
                _ => error,
            })?;
        let value = management::parsed(response, &[200, 201])?;
        verify_scope(&value, library, namespace)?;
        if verify_definition(&value["logical_library"])? != request
            || value["logical_library"]["revision"] != 1
        {
            return Err(ClientError::Verification(
                "逻辑带库创建回执与原请求不符".into(),
            ));
        }
        Ok(value)
    }

    pub fn list_logical_libraries(&self, library: &str, namespace: Uuid) -> Result<Value> {
        let path = base(library, namespace)?;
        let value = management::parsed(
            self.retry_request("GET", &path, None, &[(NAMESPACE, &namespace.to_string())])?,
            &[200],
        )?;
        verify_scope(&value, library, namespace)?;
        let items = value["items"]
            .as_array()
            .ok_or_else(|| ClientError::Verification("逻辑带库清单应答无效".into()))?;
        for item in items {
            let mut definition = item.clone();
            if let Some(metadata) = definition
                .as_object_mut()
                .and_then(|item| item.remove("reconciliation"))
            {
                if !metadata.is_null()
                    && (!metadata.is_object()
                        || metadata["detail"].as_str().is_none_or(str::is_empty)
                        || !metadata["operation"]
                            .as_str()
                            .and_then(|value| Uuid::parse_str(value).ok())
                            .is_some_and(|id| !id.is_nil()))
                {
                    return Err(ClientError::Verification("逻辑带库对账信息无效".into()));
                }
            }
            verify_definition(&definition)?;
        }
        Ok(value)
    }

    pub fn logical_library(&self, library: &str, namespace: Uuid, selector: &str) -> Result<Value> {
        let id = Uuid::parse_str(selector).ok();
        if !valid_name(selector) && !id.is_some_and(|id| !id.is_nil() && id.to_string() == selector)
        {
            return Err(invalid("逻辑带库选择器须为名称或规范 UUID"));
        }
        let path = format!("{}/{}", base(library, namespace)?, encode_query(selector));
        let value = management::parsed(
            self.retry_request("GET", &path, None, &[(NAMESPACE, &namespace.to_string())])?,
            &[200],
        )?;
        verify_scope(&value, library, namespace)?;
        let record = verify_definition(&value["logical_library"])?;
        if id.map_or(record.name != selector, |id| record.id != id) {
            return Err(ClientError::Verification("逻辑带库应答与选择器不符".into()));
        }
        Ok(value)
    }
}

#[test]
fn stored_empty_library_is_readable_but_cannot_be_created() {
    let value = serde_json::json!({"version":1,"id":Uuid::new_v4(),"name":"empty","revision":2,"resources":{"drives":[],"storage_slots":[],"ie_slots":[]}});
    let mut record = verify_definition(&value).unwrap();
    assert!(record.normalize().is_err());
}

#[test]
fn logical_writes_preserve_method_only_after_explicit_refusal() {
    use super::tests::{response, server};
    use serde_json::json;
    use std::time::Duration;
    let namespace = Uuid::new_v4();
    let id = Uuid::new_v4();
    let operation = Uuid::new_v4();
    let definition = json!({"version":1,"id":id,"name":"test","resources":{"drives":["D1"],"storage_slots":[],"ie_slots":[]}});
    for method in ["POST", "PATCH", "DELETE"] {
        for refused in [false, true] {
            let mut value = json!({"version":1,"namespace":namespace,"library_serial":"LIB","operation":operation,"fingerprint":"a".repeat(64),"deleted":method=="DELETE","logical_library":definition});
            value["logical_library"]["revision"] = json!(if method == "POST" { 1 } else { 2 });
            let (a, ta) = server(
                response(
                    503,
                    if refused {
                        r#"{"error":"writer_route_unavailable","dispatched":false}"#
                    } else {
                        "{}"
                    },
                ),
                Duration::ZERO,
            );
            let (b, tb) = server(response(200, &value.to_string()), Duration::ZERO);
            let client = FdbClient::new([a, b])
                .unwrap()
                .with_timeouts(Duration::from_secs(3), Duration::from_secs(1));
            let result = if method == "POST" {
                client.create_logical_library(
                    "LIB",
                    namespace,
                    &serde_json::from_value(definition.clone()).unwrap(),
                )
            } else {
                let replacement = (method == "PATCH").then(|| {
                    serde_json::from_value(
                        json!({"name":"test","resources":definition["resources"]}),
                    )
                    .unwrap()
                });
                client.change_logical_library(
                    "LIB",
                    namespace,
                    id,
                    ChangeLogicalLibrary {
                        version: 1,
                        operation,
                        revision: 1,
                        replacement,
                    },
                )
            };
            let first = String::from_utf8(ta.join().unwrap()).unwrap();
            let second = String::from_utf8(tb.join().unwrap()).unwrap();
            assert!(first.starts_with(method));
            if refused {
                assert!(second.starts_with(method), "{second}");
                assert_eq!(
                    first.split_once("\r\n\r\n").unwrap().1,
                    second.split_once("\r\n\r\n").unwrap().1
                );
            } else {
                assert!(second.starts_with("GET "));
                assert!(
                    second.contains(&if method == "POST" { id } else { operation }.to_string())
                );
            }
            assert_eq!(result.unwrap(), value);
        }
    }
}

#[test]
fn list_logical_libraries_accepts_reconciliation_metadata() {
    use crate::client::fdb::tests::{response, server};
    use serde_json::json;
    let namespace = Uuid::new_v4();
    let id = Uuid::new_v4();
    for (metadata, valid) in [
        (Value::Null, true),
        (
            json!({"operation":Uuid::new_v4(),"observed_at":"2026-12-22T09:00:00Z","detail":"inventory changed"}),
            true,
        ),
        (
            json!({"operation":"bad","detail":"inventory changed"}),
            false,
        ),
    ] {
        let body = json!({"version":1,"library_serial":"LIB","namespace":namespace,"items":[{
            "version":1,"id":id,"name":"test","revision":1,"resources":{"drives":["DRV"],"storage_slots":[1001],"ie_slots":[]},"reconciliation":metadata
        }]});
        let (endpoint, worker) =
            server(response(200, &body.to_string()), std::time::Duration::ZERO);
        let client = FdbClient::new([endpoint]).unwrap();
        let result = client.list_logical_libraries("LIB", namespace);
        if valid {
            assert_eq!(result.unwrap(), body);
        } else {
            assert!(matches!(result, Err(ClientError::Verification(_))));
        }
        worker.join().unwrap();
    }
}
