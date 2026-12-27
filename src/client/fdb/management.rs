//! Library-scoped management requests and pool metadata. Only fixed, durably checkpointed identities are
//! submitted. The checkpoint is not a task database; FDB owns all task states.
use super::*;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const NS: &str = "x-tapers-catalog-namespace";
const LOGICAL_LIBRARY: &str = "x-tapers-logical-library";

fn verify_logical_scope(value: &Value, logical: Option<Uuid>) -> Result<()> {
    if value["logical_library"] != json!(logical) {
        return Err(ClientError::Verification(
            "管理响应的逻辑带库范围不符".into(),
        ));
    }
    Ok(())
}
fn pool_headers(namespace: &str, logical: Option<Uuid>) -> Result<Vec<(&'static str, String)>> {
    let mut headers = vec![(NS, namespace.to_owned())];
    if let Some(logical) = logical {
        if logical.is_nil() {
            return Err(invalid("逻辑带库 UUID 不能为零"));
        }
        headers.push((LOGICAL_LIBRARY, logical.to_string()));
    }
    Ok(headers)
}
fn header_refs<'a>(headers: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
    headers
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect()
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum ManagementIntent {
    Native {
        change: Value,
    },
    LibraryRescan,
    TapeAssign {
        barcode: String,
        pool_selector: String,
        confirm_format: bool,
        force_format: bool,
    },
    TapeMove {
        barcode: String,
        destination: String,
        pool_selector: Option<String>,
    },
    Create {
        name: String,
        file_limit: u64,
    },
    CreateSelected {
        name: String,
        file_limit: u64,
        tapes: Vec<String>,
        confirm_format: bool,
    },
    Set {
        selector: String,
        attribute: String,
        value: String,
    },
    Delete {
        selector: String,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagementRequestFile {
    version: u8,
    library: String,
    namespace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    logical_library: Option<Uuid>,
    input: ManagementIntent,
    request: Value,
    fingerprint: String,
}
pub(super) fn uuid(text: &str) -> Result<Uuid> {
    Uuid::parse_str(text)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == text)
        .ok_or_else(|| invalid("标识须为规范非零UUID"))
}
fn name(text: &str) -> bool {
    !text.is_empty() && text.len() <= 255 && !text.contains(['/', '\0'])
}
pub(super) fn base(library: &str) -> Result<String> {
    Client::new(Vec::<String>::new()).with_library(library)?;
    Ok(format!("/libraries/{}/admin", encode_query(library)))
}
fn valid_tapes(tapes: &[String]) -> bool {
    (1..=100).contains(&tapes.len())
        && tapes.iter().all(|tape| super::queries::barcode(tape))
        && tapes.iter().collect::<std::collections::HashSet<_>>().len() == tapes.len()
}

fn patch(attribute: &str, value: &str) -> Result<Value> {
    let value = match attribute {
        "name" if name(value) => json!(value),
        "media_restriction"
            if matches!(
                value,
                "none"
                    | "L5"
                    | "L6"
                    | "L7"
                    | "L8"
                    | "L9"
                    | "M8"
                    | "JB"
                    | "JC"
                    | "JD"
                    | "JE"
                    | "JY"
                    | "JZ"
                    | "JV"
                    | "JK"
                    | "JL"
                    | "JM"
                    | "JF"
            ) =>
        {
            json!(value)
        }
        "file_limit" => json!(
            value
                .parse::<u64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| invalid("file_limit须为正整数"))?
        ),
        "mount_limit" | "low_space_warning_threshold" => json!(
            value
                .parse::<u16>()
                .ok()
                .filter(|n| *n <= 32767)
                .ok_or_else(|| invalid("策略阈值须在0..=32767"))?
        ),
        "low_space_warning_enabled" | "no_space_warning_enabled" => json!(
            value
                .parse::<bool>()
                .map_err(|_| invalid("策略开关须为true或false"))?
        ),
        _ => return Err(invalid("池属性或属性值无效")),
    };
    Ok(json!({attribute:value}))
}
pub(super) fn defaults() -> Value {
    json!({"media_restriction":"none","mount_limit":0,"low_space_warning_enabled":true,"low_space_warning_threshold":0,"no_space_warning_enabled":true})
}
pub(super) fn parsed(response: Response, statuses: &[u16]) -> Result<Value> {
    if !statuses.contains(&response.status) {
        return Err(if (200..300).contains(&response.status) {
            ClientError::Verification(format!("管理响应成功状态{}与协议不符", response.status))
        } else {
            rejected(response)
        });
    }
    serde_json::from_slice(&response.body)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| ClientError::Verification("管理响应不是JSON对象".into()))
}
pub(super) fn scope(value: &Value, library: &str, namespace: &str) -> Result<()> {
    if value["library_serial"] != library || value["namespace"] != namespace {
        return Err(ClientError::Verification(
            "管理响应的带库或命名空间不符".into(),
        ));
    }
    Ok(())
}
fn check_selected_receipt(value: &Value, saved: &ManagementRequestFile) -> Result<()> {
    scope(value, &saved.library, &saved.namespace)?;
    verify_logical_scope(value, saved.logical_library)?;
    let bad = || ClientError::Verification("指定磁带创建池回执与原请求不符".into());
    let status = value["status"].as_str().ok_or_else(bad)?;
    let rows = value["tapes"].as_array().ok_or_else(bad)?;
    let requested = saved.request["tapes"].as_array().ok_or_else(bad)?;
    if value["version"] != 1
        || !matches!(
            status,
            "queued" | "running" | "blocked" | "succeeded" | "failed" | "cancelled"
        )
        || [
            "id",
            "name",
            "file_limit",
            "confirm_format",
            "created_at_millis",
            "policy",
        ]
        .iter()
        .any(|key| value[*key] != saved.request[*key])
        || rows.len() != requested.len()
        || rows.iter().zip(requested).any(|(row, barcode)| {
            row["barcode"] != *barcode
                || ["source_address", "home_address"].iter().any(|key| {
                    row[*key]
                        .as_u64()
                        .is_none_or(|addr| u16::try_from(addr).is_err())
                })
                || (status == "succeeded"
                    && (row["status"] != "succeeded"
                        || row["volume_uuid"]
                            .as_str()
                            .is_none_or(|id| uuid(id).is_err())))
        })
    {
        return Err(bad());
    }
    if status == "succeeded" {
        check_pool(&value["pool"], &saved.library)?;
        for key in ["id", "name", "file_limit", "created_at_millis", "policy"] {
            if value["pool"][key] != saved.request[key] {
                return Err(bad());
            }
        }
    } else if !value["pool"].is_null() {
        return Err(bad());
    }
    Ok(())
}

fn unknown(checkpoint: &Path, error: ClientError) -> ClientError {
    ClientError::Indeterminate(format!(
        "{}；保留请求文件{}，按原身份恢复",
        error,
        checkpoint.display()
    ))
}
impl ManagementRequestFile {
    fn digest(&self) -> String {
        let mut value = json!({"version":self.version,"library":self.library,"namespace":self.namespace,"input":self.input,"request":self.request});
        if let Some(logical) = self.logical_library {
            value["logical_library"] = json!(logical);
        }
        format!(
            "{:x}",
            sha2::Sha256::digest(serde_json::to_vec(&value).expect("JSON serializes"))
        )
    }
    fn validate(&self) -> Result<()> {
        base(&self.library)?;
        uuid(&self.namespace)?;
        if self.logical_library.is_some_and(|id| {
            id.is_nil()
                || !matches!(
                    self.input,
                    ManagementIntent::Create { .. }
                        | ManagementIntent::CreateSelected { .. }
                        | ManagementIntent::Set { .. }
                        | ManagementIntent::Delete { .. }
                )
        }) {
            return Err(invalid("逻辑带库作用域仅适用于池管理，且 UUID 不能为零"));
        }
        if self.version != 1 || self.fingerprint != self.digest() {
            return Err(invalid("管理请求文件版本或校验不符"));
        }
        let expected = match &self.input {
            ManagementIntent::Native { change } => {
                requests::PreparedManagementRequest::parse(self.request.clone())?;
                if &self.request["change"] != change
                    || self.request["library"] != self.library
                    || self.request["namespace"] != self.namespace
                {
                    return Err(invalid("管理请求作用域或原变更不符"));
                }
                self.request.clone()
            }
            ManagementIntent::TapeAssign {
                barcode,
                pool_selector,
                confirm_format,
                force_format,
            } => {
                if !super::queries::barcode(barcode) || !name(pool_selector) || !confirm_format {
                    return Err(invalid("分配条码、池或显式格式化确认无效"));
                }
                uuid(
                    self.request["operation"]
                        .as_str()
                        .ok_or_else(|| invalid("分配原任务UUID缺失"))?,
                )?;
                let change = &self.request["change"];
                for field in ["pool", "volume"] {
                    uuid(
                        change[field]
                            .as_str()
                            .ok_or_else(|| invalid("分配池或原卷UUID缺失"))?,
                    )?;
                }
                if !self.request["epoch"].as_u64().is_some_and(|n| n > 0) {
                    return Err(invalid("分配任务代次无效"));
                }
                json!({"version":1,"library":self.library,"namespace":self.namespace,"epoch":self.request["epoch"],"operation":self.request["operation"],"change":{"kind":"media-assign","barcode":barcode,"pool":change["pool"],"volume":change["volume"],"confirm_format":confirm_format,"force_format":force_format}})
            }
            ManagementIntent::LibraryRescan => {
                uuid(
                    self.request["operation"]
                        .as_str()
                        .ok_or_else(|| invalid("任务UUID缺失"))?,
                )?;
                if !self.request["epoch"].as_u64().is_some_and(|n| n > 0) {
                    return Err(invalid("任务代次无效"));
                }
                json!({"version":1,"library":self.library,"namespace":self.namespace,"epoch":self.request["epoch"],"operation":self.request["operation"],"change":{"kind":"library-rescan"}})
            }
            ManagementIntent::TapeMove {
                barcode,
                destination,
                pool_selector,
            } => {
                if !super::queries::barcode(barcode)
                    || !matches!(destination.as_str(), "homeslot" | "ieslot")
                    || pool_selector.as_ref().is_some_and(|s| !name(s))
                {
                    return Err(invalid("搬带条码、目标或池选择器无效"));
                }
                uuid(
                    self.request["operation"]
                        .as_str()
                        .ok_or_else(|| invalid("任务UUID缺失"))?,
                )?;
                if !self.request["epoch"].as_u64().is_some_and(|n| n > 0) {
                    return Err(invalid("任务代次无效"));
                }
                let change = &self.request["change"];
                if change["pool"].is_null() {
                    if pool_selector.is_some()
                        || !change["volume"].is_null()
                        || !change["revision"].is_null()
                    {
                        return Err(invalid("未分配搬带请求的池、卷和修订号必须为空"));
                    }
                } else {
                    uuid(
                        change["pool"]
                            .as_str()
                            .ok_or_else(|| invalid("池UUID无效"))?,
                    )?;
                    uuid(
                        change["volume"]
                            .as_str()
                            .ok_or_else(|| invalid("卷UUID无效"))?,
                    )?;
                    if !change["revision"].as_u64().is_some_and(|n| n > 0) {
                        return Err(invalid("磁带修订号无效"));
                    }
                }
                json!({"version":1,"library":self.library,"namespace":self.namespace,"epoch":self.request["epoch"],"operation":self.request["operation"],"change":{"kind":"media-move","barcode":barcode,"destination":destination,"pool":change["pool"],"volume":change["volume"],"revision":change["revision"]}})
            }
            ManagementIntent::Create {
                name: n,
                file_limit,
            }
            | ManagementIntent::CreateSelected {
                name: n,
                file_limit,
                ..
            } => {
                if !name(n) || *file_limit == 0 {
                    return Err(invalid("池名称或file_limit无效"));
                }
                uuid(
                    self.request["id"]
                        .as_str()
                        .ok_or_else(|| invalid("池UUID缺失"))?,
                )?;
                if !self.request["created_at_millis"]
                    .as_u64()
                    .is_some_and(|n| (1..=253402300799999).contains(&n))
                {
                    return Err(invalid("池创建时间无效"));
                }
                let mut value = json!({"version":1,"id":self.request["id"],"name":n,"file_limit":file_limit,"created_at_millis":self.request["created_at_millis"],"policy":defaults()});
                if let ManagementIntent::CreateSelected {
                    tapes,
                    confirm_format,
                    ..
                } = &self.input
                {
                    if !valid_tapes(tapes) {
                        return Err(invalid("建池须提供 1 到 100 个合法且不重复的条码"));
                    }
                    value["tapes"] = json!(tapes);
                    value["confirm_format"] = json!(confirm_format);
                }
                value
            }
            ManagementIntent::Set {
                selector,
                attribute,
                value,
            } => {
                if !name(selector) {
                    return Err(invalid("池选择器无效"));
                }
                self.management_body(Some(patch(attribute, value)?))?
            }
            ManagementIntent::Delete { selector } => {
                if !name(selector) {
                    return Err(invalid("池选择器无效"));
                }
                self.management_body(None)?
            }
        };
        if expected != self.request {
            return Err(invalid("请求正文与原始参数或身份不符"));
        }
        Ok(())
    }
    fn management_body(&self, patch: Option<Value>) -> Result<Value> {
        uuid(
            self.request["operation"]
                .as_str()
                .ok_or_else(|| invalid("任务UUID缺失"))?,
        )?;
        uuid(
            self.request["change"]["id"]
                .as_str()
                .ok_or_else(|| invalid("池UUID缺失"))?,
        )?;
        if !self.request["epoch"].as_u64().is_some_and(|v| v > 0)
            || !self.request["change"]["revision"]
                .as_u64()
                .is_some_and(|v| v > 0 && v < u64::MAX)
        {
            return Err(invalid("任务代次或修订号无效"));
        }
        let mut change = json!({"kind":if patch.is_some(){"pool"}else{"pool-delete"},"id":self.request["change"]["id"],"revision":self.request["change"]["revision"]});
        if let Some(patch) = patch {
            change["patch"] = patch;
        }
        if let Some(logical) = self.logical_library {
            change["logical_library"] = json!(logical);
        }
        Ok(
            json!({"version":1,"library":self.library,"namespace":self.namespace,"epoch":self.request["epoch"],"operation":self.request["operation"],"change":change}),
        )
    }
    pub fn is_library(&self, library: &str) -> bool {
        self.library == library
    }
    pub fn matches(&self, library: &str, input: &ManagementIntent) -> bool {
        self.matches_pool_scope(library, None, input)
    }
    pub fn matches_pool_scope(
        &self,
        library: &str,
        logical: Option<Uuid>,
        input: &ManagementIntent,
    ) -> bool {
        self.library == library && self.logical_library == logical && &self.input == input
    }
    /// Never overwrite a checkpoint, including a partial checkpoint after an I/O failure.
    pub fn save_new(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).expect("JSON serializes");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::File::open(
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?
        .sync_all()?;
        Ok(())
    }
    pub fn load(path: &Path) -> Result<Self> {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(invalid("请求检查点必须是普通文件"));
        }
        let mut bytes = Vec::new();
        (&mut file).take(16385).read_to_end(&mut bytes)?;
        if bytes.len() > 16384 {
            return Err(invalid("请求检查点超过16KiB"));
        }
        let request: Self =
            serde_json::from_slice(&bytes).map_err(|_| invalid("请求检查点损坏"))?;
        if serde_json::to_vec(&request).expect("JSON serializes") != bytes {
            return Err(invalid("请求检查点编码不是原始规范格式"));
        }
        request.validate()?;
        Ok(request)
    }
}
impl FdbClient {
    pub fn management_context(&self, library: &str) -> Result<Value> {
        let value = parsed(
            self.retry_request("GET", &format!("{}/context", base(library)?), None, &[])?,
            &[200],
        )?;
        let ns = value["namespace"]
            .as_str()
            .ok_or_else(|| invalid("目录命名空间缺失"))?;
        uuid(ns)?;
        scope(&value, library, ns)?;
        if value["version"] != 1 || !value["window"]["accepting"].as_u64().is_some_and(|v| v > 0) {
            return Err(ClientError::Verification("管理代次无效".into()));
        }
        Ok(value)
    }
    pub fn pool_page(&self, library: &str, namespace: &str, after: Option<&str>) -> Result<Value> {
        self.pool_page_in_scope(library, namespace, None, after)
    }
    pub fn pool_page_in_scope(
        &self,
        library: &str,
        namespace: &str,
        logical: Option<Uuid>,
        after: Option<&str>,
    ) -> Result<Value> {
        let page = self.metadata_page(library, namespace, "pools", logical, after)?;
        for pool in page["items"].as_array().expect("validated page") {
            check_pool(pool, library)?;
        }
        Ok(page)
    }
    pub fn management_page(
        &self,
        library: &str,
        namespace: &str,
        after: Option<&str>,
    ) -> Result<Value> {
        let value = self.metadata_page(library, namespace, "tasks", None, after)?;
        for record in value["items"].as_array().expect("validated page") {
            scope(record, library, namespace)?;
            let request = PreparedManagementRequest::parse(record["request"].clone())?;
            requests::verify_task_for_request(request.value(), record)?;
        }
        Ok(value)
    }
    fn metadata_page(
        &self,
        library: &str,
        namespace: &str,
        kind: &str,
        logical: Option<Uuid>,
        after: Option<&str>,
    ) -> Result<Value> {
        uuid(namespace)?;
        let route = format!(
            "{}/{kind}?limit=100{}",
            base(library)?,
            after
                .map(|s| format!("&after={}", encode_query(s)))
                .unwrap_or_default()
        );
        let value = parsed(
            self.retry_request(
                "GET",
                &route,
                None,
                &header_refs(&pool_headers(namespace, logical)?),
            )?,
            &[200],
        )?;
        scope(&value, library, namespace)?;
        verify_logical_scope(&value, logical)?;
        if !value["items"].is_array()
            || !(value["next"].is_null() || value["next"].as_str().is_some_and(|s| !s.is_empty()))
            || value.get("next").is_none()
        {
            return Err(ClientError::Verification("管理分页响应无效".into()));
        }
        Ok(value)
    }
    pub fn pool(&self, library: &str, namespace: &str, selector: &str) -> Result<Value> {
        self.pool_in_scope(library, namespace, None, selector)
    }

    /// Check a prospective pool's tape selection against the active inventory.
    pub fn preview_pool_create(
        &self,
        library: &str,
        namespace: &str,
        logical: Option<Uuid>,
        name: &str,
        file_limit: u64,
        tapes: &[String],
    ) -> Result<Value> {
        uuid(namespace)?;
        if !valid_tapes(tapes) || file_limit == 0 {
            return Err(invalid(
                "池文件上限须大于零，预检须提供 1 到 100 个合法且不重复的条码",
            ));
        }
        let body = json!({"version":1,"name":name,"file_limit":file_limit,"tapes":tapes});
        let value = parsed(
            self.retry_request(
                "POST",
                &format!("{}/pool-create/preview", base(library)?),
                Some(body.to_string().as_bytes()),
                &header_refs(&pool_headers(namespace, logical)?),
            )?,
            &[200],
        )?;
        scope(&value, library, namespace)?;
        verify_logical_scope(&value, logical)?;
        let bad = || ClientError::Verification("池创建预检应答与原选择不一致".into());
        let rows = value["tapes"].as_array().ok_or_else(bad)?;
        let name_available = value["name_available"].as_bool().ok_or_else(bad)?;
        let rows_match = rows.len() == tapes.len()
            && rows.iter().zip(tapes).all(|(row, barcode)| {
                row["barcode"] == barcode.as_str()
                    && match row["status"].as_str() {
                        Some("eligible" | "assigned" | "reserved" | "home_conflict") => {
                            row["home_address"]
                                .as_u64()
                                .is_some_and(|address| u16::try_from(address).is_ok())
                        }
                        Some(
                            "not_observed" | "not_in_storage" | "cleaning" | "out_of_scope"
                            | "home_unknown" | "home_occupied",
                        ) => row["home_address"].is_null(),
                        _ => false,
                    }
            });
        let eligible = name_available && rows.iter().all(|row| row["status"] == "eligible");
        if value["version"] != 1
            || value["name"] != name
            || value["file_limit"] != file_limit
            || value["status"] != if eligible { "eligible" } else { "blocked" }
            || !rows_match
            || value["owner_epoch"].as_u64().is_none_or(|owner| owner == 0)
            || value["inventory_observed_at"]
                .as_str()
                .is_none_or(|time| chrono::DateTime::parse_from_rfc3339(time).is_err())
        {
            return Err(bad());
        }
        Ok(value)
    }

    pub fn pool_in_scope(
        &self,
        library: &str,
        namespace: &str,
        logical: Option<Uuid>,
        selector: &str,
    ) -> Result<Value> {
        uuid(namespace)?;
        if !name(selector) {
            return Err(invalid("池选择器无效"));
        }
        let value = parsed(
            self.retry_request(
                "GET",
                &format!("{}/pools/{}", base(library)?, encode_query(selector)),
                None,
                &header_refs(&pool_headers(namespace, logical)?),
            )?,
            &[200],
        )?;
        scope(&value, library, namespace)?;
        verify_logical_scope(&value, logical)?;
        check_pool(&value["pool"], library)?;
        Ok(value)
    }
    pub fn prepare_management(
        &self,
        library: &str,
        input: ManagementIntent,
    ) -> Result<ManagementRequestFile> {
        self.prepare_pool_management(library, None, input)
    }
    pub fn prepare_pool_management(
        &self,
        library: &str,
        logical: Option<Uuid>,
        input: ManagementIntent,
    ) -> Result<ManagementRequestFile> {
        if logical.is_some_and(|id| {
            id.is_nil()
                || !matches!(
                    input,
                    ManagementIntent::Create { .. }
                        | ManagementIntent::CreateSelected { .. }
                        | ManagementIntent::Set { .. }
                        | ManagementIntent::Delete { .. }
                )
        }) {
            return Err(invalid("逻辑带库作用域仅适用于池管理，且 UUID 不能为零"));
        }
        // Validate command parameters before contacting the server.
        match &input {
            ManagementIntent::Native { .. } => {
                return Err(invalid("原生变更请使用prepare_control固定请求"));
            }
            ManagementIntent::LibraryRescan => {}
            ManagementIntent::TapeAssign {
                barcode,
                pool_selector,
                confirm_format,
                ..
            } if super::queries::barcode(barcode) && name(pool_selector) && *confirm_format => {}
            ManagementIntent::TapeMove {
                barcode,
                destination,
                pool_selector,
            } if super::queries::barcode(barcode)
                && matches!(destination.as_str(), "homeslot" | "ieslot")
                && pool_selector.as_ref().is_none_or(|s| name(s)) => {}
            ManagementIntent::Create {
                name: n,
                file_limit,
            } if name(n) && *file_limit > 0 => {}
            ManagementIntent::CreateSelected {
                name: n,
                file_limit,
                tapes,
                ..
            } if name(n) && *file_limit > 0 && valid_tapes(tapes) => {}
            ManagementIntent::Set {
                selector,
                attribute,
                value,
            } if name(selector) => {
                patch(attribute, value)?;
            }
            ManagementIntent::Delete { selector } if name(selector) => {}
            _ => return Err(invalid("管理参数无效")),
        }
        let context = self.management_context(library)?;
        let namespace = context["namespace"]
            .as_str()
            .expect("validated namespace")
            .to_owned();
        let request = match &input {
            ManagementIntent::Native { .. } => unreachable!("checked before HTTP"),
            ManagementIntent::TapeAssign {
                barcode,
                pool_selector,
                confirm_format,
                force_format,
            } => {
                let pool = self.pool(library, &namespace, pool_selector)?;
                let tape = self.tape(library, &namespace, None, barcode)?;
                if !tape["tape"]["assignment"].is_null() {
                    return Err(invalid("分配仅支持未分配磁带"));
                }
                json!({"version":1,"library":library,"namespace":namespace,"epoch":context["window"]["accepting"],"operation":Uuid::new_v4().to_string(),"change":{"kind":"media-assign","barcode":barcode,"pool":pool["pool"]["id"],"volume":Uuid::new_v4().to_string(),"confirm_format":confirm_format,"force_format":force_format}})
            }
            ManagementIntent::LibraryRescan => {
                json!({"version":1,"library":library,"namespace":namespace,"epoch":context["window"]["accepting"],"operation":Uuid::new_v4().to_string(),"change":{"kind":"library-rescan"}})
            }
            ManagementIntent::TapeMove {
                barcode,
                destination,
                pool_selector,
            } => {
                let pool = pool_selector
                    .as_ref()
                    .map(|selector| self.pool(library, &namespace, selector))
                    .transpose()?;
                let pool_id = pool
                    .as_ref()
                    .map(|p| p["pool"]["id"].as_str().expect("validated pool"));
                let tape = self.tape(library, &namespace, pool_id, barcode)?;
                let assignment = &tape["tape"]["assignment"];
                if !assignment.is_null() && assignment["volume"].is_null() {
                    return Err(invalid("已分配磁带尚未绑定卷身份，不能准备搬带请求"));
                }
                json!({"version":1,"library":library,"namespace":namespace,"epoch":context["window"]["accepting"],"operation":Uuid::new_v4().to_string(),"change":{"kind":"media-move","barcode":barcode,"destination":destination,"pool":assignment["pool"],"volume":assignment["volume"],"revision":assignment["revision"]}})
            }
            ManagementIntent::Create { name, file_limit }
            | ManagementIntent::CreateSelected {
                name, file_limit, ..
            } => {
                let time = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|_| invalid("系统时间无效"))?
                    .as_millis();
                let mut value = json!({"version":1,"id":Uuid::new_v4().to_string(),"name":name,"file_limit":file_limit,"created_at_millis":time as u64,"policy":defaults()});
                if let ManagementIntent::CreateSelected {
                    tapes,
                    confirm_format,
                    ..
                } = &input
                {
                    value["tapes"] = json!(tapes);
                    value["confirm_format"] = json!(confirm_format);
                }
                value
            }
            ManagementIntent::Set { selector, .. } | ManagementIntent::Delete { selector } => {
                let pool = self.pool_in_scope(library, &namespace, logical, selector)?;
                let mut change = json!({"kind":"pool-delete","id":pool["pool"]["id"],"revision":pool["pool"]["revision"]});
                if let ManagementIntent::Set {
                    attribute, value, ..
                } = &input
                {
                    change["kind"] = json!("pool");
                    change["patch"] = patch(attribute, value)?;
                }
                if let Some(logical) = logical {
                    change["logical_library"] = json!(logical);
                }
                json!({"version":1,"library":library,"namespace":namespace,"epoch":context["window"]["accepting"],"operation":Uuid::new_v4().to_string(),"change":change})
            }
        };
        let mut prepared = ManagementRequestFile {
            version: 1,
            library: library.into(),
            namespace,
            logical_library: logical,
            input,
            request,
            fingerprint: String::new(),
        };
        prepared.fingerprint = prepared.digest();
        prepared.validate()?;
        Ok(prepared)
    }
    /// Requires the exact checkpoint saved before the first mutation request.
    pub fn submit_management(&self, checkpoint: &Path) -> Result<Value> {
        let p = ManagementRequestFile::load(checkpoint)?;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(checkpoint)?
            .sync_all()?;
        std::fs::File::open(
            checkpoint
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?
        .sync_all()?;
        let (method, route, statuses) = match &p.input {
            ManagementIntent::Native { change } if change["kind"] == "library-rescan" => (
                "POST",
                format!("{}/library/rescan", base(&p.library)?),
                vec![200, 202],
            ),
            ManagementIntent::Native { .. } => (
                "POST",
                format!("{}/requests", base(&p.library)?),
                vec![200, 202],
            ),
            ManagementIntent::TapeAssign { barcode, .. } => (
                "POST",
                format!(
                    "{}/tapes/{}/assign",
                    base(&p.library)?,
                    encode_query(barcode)
                ),
                vec![202],
            ),
            ManagementIntent::LibraryRescan => (
                "POST",
                format!("{}/library/rescan", base(&p.library)?),
                vec![202],
            ),
            ManagementIntent::TapeMove { barcode, .. } => (
                "POST",
                format!("{}/tapes/{}/move", base(&p.library)?, encode_query(barcode)),
                vec![202],
            ),
            ManagementIntent::Create { .. } => (
                "POST",
                format!("{}/pools", base(&p.library)?),
                vec![200, 201],
            ),
            ManagementIntent::CreateSelected { .. } => (
                "POST",
                format!("{}/pools", base(&p.library)?),
                vec![200, 202],
            ),
            ManagementIntent::Set { .. } => (
                "PATCH",
                format!(
                    "{}/pools/{}",
                    base(&p.library)?,
                    p.request["change"]["id"].as_str().expect("validated id")
                ),
                vec![202],
            ),
            ManagementIntent::Delete { .. } => (
                "DELETE",
                format!(
                    "{}/pools/{}",
                    base(&p.library)?,
                    p.request["change"]["id"].as_str().expect("validated id")
                ),
                vec![202],
            ),
        };
        let bytes = serde_json::to_vec(&p.request).expect("JSON serializes");
        let mut headers = pool_headers(&p.namespace, p.logical_library)?;
        headers.push(("content-type", "application/json".into()));
        let headers = header_refs(&headers);
        let response = match self.writer_request(method, &route, Some(&bytes), &headers) {
            Ok(r) => r,
            Err(e @ ClientError::Indeterminate(_)) => {
                let value = self
                    .saved_management_status(&p, checkpoint, false)
                    .map_err(|_| unknown(checkpoint, e))?;
                if matches!(p.input, ManagementIntent::Create { .. }) {
                    for field in ["id", "name", "file_limit", "created_at_millis", "policy"] {
                        if value["pool"][field] != p.request[field] {
                            return Err(unknown(
                                checkpoint,
                                ClientError::Verification(format!("池回执{field}与原请求不符")),
                            ));
                        }
                    }
                }
                return Ok(value);
            }
            Err(e) => return Err(unknown(checkpoint, e)),
        };
        if !statuses.contains(&response.status) {
            return Err(if (200..300).contains(&response.status) {
                unknown(
                    checkpoint,
                    ClientError::Verification(format!(
                        "管理响应成功状态{}与协议不符",
                        response.status
                    )),
                )
            } else {
                rejected(response)
            });
        }
        let result = (|| {
            let value = parsed(response, &statuses)?;
            if matches!(p.input, ManagementIntent::Create { .. }) {
                scope(&value, &p.library, &p.namespace)?;
                verify_logical_scope(&value, p.logical_library)?;
                check_pool(&value["pool"], &p.library)?;
                for field in ["id", "name", "file_limit", "created_at_millis", "policy"] {
                    if value["pool"][field] != p.request[field] {
                        return Err(ClientError::Verification(format!(
                            "池创建回执{field}与原请求不符"
                        )));
                    }
                }
            } else if matches!(p.input, ManagementIntent::CreateSelected { .. }) {
                check_selected_receipt(&value, &p)?;
            } else {
                check_task(&value, &p)?;
            }
            Ok(value)
        })();
        result.map_err(|e| unknown(checkpoint, e))
    }

    /// Query an original selected-tape creation without submitting a mutation.
    pub fn selected_pool_create_status(
        &self,
        library: &str,
        namespace: Uuid,
        logical: Option<Uuid>,
        id: Uuid,
    ) -> Result<Value> {
        if namespace.is_nil() || id.is_nil() {
            return Err(invalid("原创建 UUID 和命名空间须非零"));
        }
        let route = format!("{}/pool-create/{id}", base(library)?);
        let value = parsed(
            self.retry_request(
                "GET",
                &route,
                None,
                &header_refs(&pool_headers(&namespace.to_string(), logical)?),
            )?,
            &[200],
        )?;
        scope(&value, library, &namespace.to_string())?;
        verify_logical_scope(&value, logical)?;
        if value["id"] != json!(id) || value["version"] != 1 {
            return Err(ClientError::Verification("查询到的建池回执身份不符".into()));
        }
        Ok(value)
    }

    pub fn management_request_status(&self, checkpoint: &Path, cancel: bool) -> Result<Value> {
        let p = ManagementRequestFile::load(checkpoint)?;
        self.saved_management_status(&p, checkpoint, cancel)
    }

    fn saved_management_status(
        &self,
        p: &ManagementRequestFile,
        checkpoint: &Path,
        cancel: bool,
    ) -> Result<Value> {
        if matches!(p.input, ManagementIntent::Create { .. }) {
            if cancel {
                return Err(invalid("池创建是原子事务，没有可取消的异步任务"));
            }
            return self.pool_in_scope(
                &p.library,
                &p.namespace,
                p.logical_library,
                p.request["id"].as_str().expect("validated id"),
            );
        }
        if matches!(p.input, ManagementIntent::CreateSelected { .. }) {
            if cancel {
                return Err(invalid("带磁带的建池请求须按原介质状态核对"));
            }
            let value = self.selected_pool_create_status(
                &p.library,
                uuid(&p.namespace)?,
                p.logical_library,
                uuid(p.request["id"].as_str().expect("validated id"))?,
            )?;
            check_selected_receipt(&value, &p)?;
            return Ok(value);
        }
        let route = format!(
            "{}/tasks/{}/{}{}",
            base(&p.library)?,
            p.request["epoch"],
            p.request["operation"]
                .as_str()
                .expect("validated operation"),
            if cancel { "/cancel" } else { "" }
        );
        let result = (|| {
            let value = parsed(
                self.task_status_request(&route, &p.namespace, cancel, None)?,
                &[200],
            )?;
            check_task(&value, &p)?;
            Ok(value)
        })();
        if cancel {
            result.map_err(|error| match error {
                ClientError::Rejected { .. } => error,
                _ => unknown(checkpoint, error),
            })
        } else {
            result
        }
    }
}
pub(super) fn check_pool(p: &Value, library: &str) -> Result<()> {
    super::pools::verify_pool(p, library).map(|_| ())
}

fn check_task(task: &Value, p: &ManagementRequestFile) -> Result<()> {
    requests::verify_task_for_request(&p.request, task)
}

#[derive(Debug, PartialEq, Eq)]
pub enum LibraryRescanSubmission {
    Accepted(crate::management_task_id::ManagementTaskId),
    InProgress(crate::management_task_id::ManagementTaskId),
}

impl FdbClient {
    /// Submit a fresh scan unless the library already has a queued or running scan.
    pub fn rescan_library(&self, library: &str) -> Result<LibraryRescanSubmission> {
        use crate::management_task_id::ManagementTaskId;

        let route = format!("{}/library/rescan", base(library)?);
        let response = self.writer_request("POST", &route, None, &[])?;
        let successful_status = (200..300).contains(&response.status);
        let in_progress =
            response.status == 409 && response.json()["error"] == "rescan_in_progress";
        let id = parsed(response, &[if in_progress { 409 } else { 202 }])
            .and_then(|receipt| {
                receipt["task_id"]
                    .as_str()
                    .and_then(|id| id.parse::<ManagementTaskId>().ok())
                    .filter(|id| id.library == library)
                    .ok_or_else(|| ClientError::Verification("扫描回执任务号无效或带库不符".into()))
            })
            .map_err(|error| match error {
                ClientError::Verification(reason) if successful_status => {
                    ClientError::Indeterminate(format!(
                        "带库 {library} 的扫描可能已受理，回执无法核验：{reason}。请使用 task list -l {library} 核对"
                    ))
                }
                other => other,
            })?;
        Ok(if in_progress {
            LibraryRescanSubmission::InProgress(id)
        } else {
            LibraryRescanSubmission::Accepted(id)
        })
    }

    pub fn management_task_by_id(
        &self,
        id: &crate::management_task_id::ManagementTaskId,
    ) -> Result<Option<Value>> {
        self.management_task_id_request(id, false)
    }
    pub fn cancel_management_task_by_id(
        &self,
        id: &crate::management_task_id::ManagementTaskId,
    ) -> Result<Option<Value>> {
        self.management_task_id_request(id, true)
    }
    fn task_status_request(
        &self,
        route: &str,
        namespace: &str,
        cancel: bool,
        body: Option<&[u8]>,
    ) -> Result<Response> {
        let headers = [(NS, namespace)];
        if !cancel {
            return self.retry_request("GET", route, None, &headers);
        }
        match self.writer_request("POST", route, body, &headers) {
            Err(e @ ClientError::Indeterminate(_)) => {
                let task = route.strip_suffix("/cancel").expect("cancel route");
                match self.retry_request("GET", task, None, &headers) {
                    Ok(r) if r.status == 200 && r.json()["status"] == "cancelled" => Ok(r),
                    _ => Err(e),
                }
            }
            other => other,
        }
    }
    fn management_task_id_request(
        &self,
        id: &crate::management_task_id::ManagementTaskId,
        cancel: bool,
    ) -> Result<Option<Value>> {
        let route = format!(
            "{}/tasks/{}/{}{}",
            base(&id.library)?,
            id.epoch,
            id.operation,
            if cancel { "/cancel" } else { "" }
        );
        let response =
            self.task_status_request(&route, &id.namespace.to_string(), cancel, Some(b"{}"));
        let response = response.map_err(|error| {
            if cancel {
                ClientError::Indeterminate(error.to_string())
            } else {
                error
            }
        })?;
        if response.status == 404 {
            return Ok(None);
        }
        let value = parsed(response, &[200])?;
        let verify = (|| {
            if crate::management_task_id::ManagementTaskId::from_receipt(&value).map_err(invalid)?
                != *id
            {
                return Err(ClientError::Verification("任务回执与完整任务号不符".into()));
            }
            let request = PreparedManagementRequest::parse(value["request"].clone())?;
            requests::verify_task_for_request(request.value(), &value)
        })();
        verify.map_err(|error| {
            if cancel {
                ClientError::Indeterminate(error.to_string())
            } else {
                error
            }
        })?;
        Ok(Some(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn prepared() -> ManagementRequestFile {
        let mut p = ManagementRequestFile {
            version: 1,
            library: "LIB 中文".into(),
            namespace: Uuid::new_v4().to_string(),
            logical_library: None,
            input: ManagementIntent::Create {
                name: "归档".into(),
                file_limit: 100,
            },
            request: json!({"version":1,"id":Uuid::new_v4().to_string(),"name":"归档","file_limit":100,"created_at_millis":1_793_405_000_123u64,"policy":defaults()}),
            fingerprint: String::new(),
        };
        p.fingerprint = p.digest();
        p
    }
    fn queued(p: &ManagementRequestFile) -> Value {
        use sha2::{Digest, Sha256};
        let mut value = json!({"version":1,"library_serial":p.library,"namespace":p.namespace,"epoch":p.request["epoch"],"operation":p.request["operation"],"request":p.request,"fingerprint":format!("{:x}",Sha256::digest(p.request.to_string().as_bytes())),"status":"queued","owner_epoch":0,"created_at_millis":1,"completed_at_millis":null,"result":null});
        if matches!(
            p.request["change"]["kind"].as_str(),
            Some("media-assign" | "media-move")
        ) {
            value["execution"] = Value::Null;
        }
        value
    }
    fn dir() -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("tapers-pool-client-{}", Uuid::new_v4()));
        std::fs::create_dir(&p).unwrap();
        p
    }
    #[test]
    fn assignment_checkpoint_pins_volume_and_requires_explicit_format_confirmation() {
        use super::super::tests::{response, server};
        let mut p = prepared();
        p.input = ManagementIntent::TapeAssign {
            barcode: "TEST01L8".into(),
            pool_selector: "archive".into(),
            confirm_format: true,
            force_format: true,
        };
        p.request = json!({"version":1,"library":p.library,"namespace":p.namespace,"epoch":1,"operation":Uuid::new_v4().to_string(),"change":{"kind":"media-assign","barcode":"TEST01L8","pool":Uuid::new_v4().to_string(),"volume":Uuid::new_v4().to_string(),"confirm_format":true,"force_format":true}});
        p.fingerprint = p.digest();
        let root = dir();
        let path = root.join("assign.json");
        p.save_new(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let receipt = queued(&p);
        let (address, worker) = server(response(202, &receipt.to_string()), Duration::ZERO);
        assert_eq!(
            FdbClient::new([address])
                .unwrap()
                .submit_management(&path)
                .unwrap(),
            receipt
        );
        assert!(
            String::from_utf8(worker.join().unwrap())
                .unwrap()
                .starts_with(
                    "POST /libraries/LIB%20%E4%B8%AD%E6%96%87/admin/tapes/TEST01L8/assign "
                )
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        if let ManagementIntent::TapeAssign { confirm_format, .. } = &mut p.input {
            *confirm_format = false;
        }
        p.fingerprint = p.digest();
        assert!(p.validate().is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn rescan_preserves_definite_queue_rejection_without_resubmitting() {
        use super::super::tests::{response, server};

        for (body, rejected) in [
            (r#"{"error":"queue_full","detail":"队列已满"}"#, true),
            (r#"{"error":"rate_limit"}"#, false),
        ] {
            let (address, worker) = server(response(429, body), Duration::ZERO);
            let fallback = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            fallback.set_nonblocking(true).unwrap();
            let client = FdbClient::new([address, fallback.local_addr().unwrap().to_string()])
                .unwrap()
                .with_timeouts(Duration::from_secs(2), Duration::from_millis(500));
            let error = client.rescan_library("LIB").unwrap_err();
            if rejected {
                assert!(
                    matches!(error, ClientError::Rejected { status: 429, body: actual }
                    if serde_json::from_str::<Value>(&actual).unwrap()["error"] == "queue_full")
                );
            } else {
                assert!(matches!(error, ClientError::Indeterminate(_)));
            }
            assert!(
                worker
                    .join()
                    .unwrap()
                    .starts_with(b"POST /libraries/LIB/admin/library/rescan ")
            );
            assert_eq!(
                fallback.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn rescan_skips_metadata_only_endpoints_without_waiting_for_retry_budget() {
        use super::super::tests::{response, server};

        let readonly =
            r#"{"error":"writer_route_unavailable","dispatched":false,"reason":"metadata_only"}"#;
        let (first, first_request) = server(response(503, readonly), Duration::ZERO);
        let (second, second_request) = server(response(503, readonly), Duration::ZERO);
        let client = FdbClient::new([first, second])
            .unwrap()
            .with_timeouts(Duration::from_secs(4), Duration::from_secs(1));
        let started = std::time::Instant::now();
        assert!(matches!(client.rescan_library("LIB"),
            Err(ClientError::Rejected { status: 503, body })
                if serde_json::from_str::<Value>(&body).unwrap()["reason"] == "metadata_only"));
        assert!(started.elapsed() < Duration::from_secs(2));
        let route = b"POST /libraries/LIB/admin/library/rescan ";
        assert!(first_request.join().unwrap().starts_with(route));
        assert!(second_request.join().unwrap().starts_with(route));
    }

    #[tokio::test]
    async fn rescan_retries_busy_owner_without_revisiting_metadata_only_endpoint() {
        use axum::{Router, http::StatusCode, routing::post};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let id = format!("{}:LIB:1:{}", Uuid::new_v4(), Uuid::new_v4());
        let mut endpoints = Vec::new();
        let mut counts = Vec::new();
        let mut servers = Vec::new();
        for metadata_only in [true, false] {
            let count = Arc::new(AtomicUsize::new(0));
            let requests = count.clone();
            let task_id = id.clone();
            let app = Router::new().route(
                "/libraries/LIB/admin/library/rescan",
                post(move || async move {
                    let attempt = requests.fetch_add(1, Ordering::Relaxed);
                    if metadata_only || attempt == 0 {
                        let mut body =
                            json!({"error":"writer_route_unavailable","dispatched":false});
                        if metadata_only {
                            body["reason"] = json!("metadata_only");
                        }
                        (StatusCode::SERVICE_UNAVAILABLE, body.to_string())
                    } else {
                        (StatusCode::ACCEPTED, json!({"task_id":task_id}).to_string())
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            endpoints.push(listener.local_addr().unwrap().to_string());
            counts.push(count);
            servers.push(tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap()
            }));
        }
        endpoints.insert(1, endpoints[0].clone());
        let result = tokio::task::spawn_blocking(move || {
            FdbClient::new(endpoints)
                .unwrap()
                .with_timeouts(Duration::from_secs(4), Duration::from_secs(1))
                .rescan_library("LIB")
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            result,
            LibraryRescanSubmission::Accepted(id.parse().unwrap())
        );
        assert_eq!(counts[0].load(Ordering::Relaxed), 1);
        assert_eq!(counts[1].load(Ordering::Relaxed), 2);
        for server in servers {
            server.abort();
        }
    }

    #[tokio::test]
    async fn rescan_reports_connection_failure_when_only_some_endpoints_are_metadata_only() {
        use axum::{Router, http::StatusCode, routing::post};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let attempts = Arc::new(AtomicUsize::new(0));
        let requests = attempts.clone();
        let app = Router::new().route(
            "/libraries/LIB/admin/library/rescan",
            post(move || async move {
                requests.fetch_add(1, Ordering::Relaxed);
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    r#"{"error":"writer_route_unavailable","dispatched":false,"reason":"metadata_only"}"#,
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // Keep this address reserved without listening so connect is refused.
        let unused = tokio::net::TcpSocket::new_v4().unwrap();
        unused.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let unreachable = unused.local_addr().unwrap().to_string();
        for retry in [Duration::ZERO, Duration::from_millis(400)] {
            for readonly_first in [true, false] {
                let before = attempts.load(Ordering::Relaxed);
                let mut endpoints = [address.clone(), unreachable.clone()];
                if !readonly_first {
                    endpoints.reverse();
                }
                let result = tokio::task::spawn_blocking(move || {
                    FdbClient::new(endpoints)
                        .unwrap()
                        .with_timeouts(retry, Duration::from_secs(1))
                        .rescan_library("LIB")
                })
                .await
                .unwrap();
                assert!(
                    matches!(result, Err(ClientError::NoLeader(_))),
                    "{result:?}"
                );
                assert_eq!(attempts.load(Ordering::Relaxed), before + 1);
            }
        }
        server.abort();
    }

    #[test]
    fn rescan_does_not_retry_a_catalog_unavailable_response_without_dispatch_proof() {
        use super::super::tests::{response, server};

        let (address, worker) = server(
            response(503, r#"{"error":"catalog_unavailable","retryable":true}"#),
            Duration::ZERO,
        );
        let fallback = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        fallback.set_nonblocking(true).unwrap();
        let result = FdbClient::new([address, fallback.local_addr().unwrap().to_string()])
            .unwrap()
            .with_timeouts(Duration::from_secs(2), Duration::from_secs(1))
            .rescan_library("LIB");
        assert!(
            matches!(result, Err(ClientError::Indeterminate(_))),
            "{result:?}"
        );
        assert!(
            worker
                .join()
                .unwrap()
                .starts_with(b"POST /libraries/LIB/admin/library/rescan ")
        );
        assert_eq!(
            fallback.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn rescan_treats_unverifiable_success_as_indeterminate_without_resubmitting() {
        use super::super::tests::{response, server};

        let other = json!({
            "task_id": format!("{}:OTHER:1:{}", Uuid::new_v4(), Uuid::new_v4())
        })
        .to_string();
        for (status, body, expected_reason) in [
            (202, "{}", "任务号无效"),
            (202, "{", "不是JSON对象"),
            (202, other.as_str(), "带库不符"),
            (200, "{}", "成功状态200与协议不符"),
        ] {
            let (address, worker) = server(response(status, body), Duration::ZERO);
            let fallback = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            fallback.set_nonblocking(true).unwrap();
            let client = FdbClient::new([address, fallback.local_addr().unwrap().to_string()])
                .unwrap()
                .with_timeouts(Duration::from_secs(2), Duration::from_millis(500));
            let error = client.rescan_library("LIB").unwrap_err();
            assert!(matches!(error, ClientError::Indeterminate(reason)
                if reason.contains(expected_reason) && reason.contains("task list -l LIB")));
            assert!(
                worker
                    .join()
                    .unwrap()
                    .starts_with(b"POST /libraries/LIB/admin/library/rescan ")
            );
            assert_eq!(
                fallback.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn rescan_reuses_the_durable_management_protocol_and_rejects_bad_receipts() {
        use super::super::tests::{response, server};
        let mut p = prepared();
        p.input = ManagementIntent::LibraryRescan;
        p.request = json!({"version":1,"library":p.library,"namespace":p.namespace,"epoch":1,"operation":Uuid::new_v4().to_string(),"change":{"kind":"library-rescan"}});
        p.fingerprint = p.digest();
        let dir = dir();
        let path = dir.join("rescan.json");
        p.save_new(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let receipt = queued(&p);
        let (address, worker) = server(response(202, &receipt.to_string()), Duration::ZERO);
        let task = FdbClient::new([address])
            .unwrap()
            .submit_management(&path)
            .unwrap();
        assert_eq!(task, receipt);
        assert!(
            String::from_utf8(worker.join().unwrap())
                .unwrap()
                .starts_with("POST /libraries/LIB%20%E4%B8%AD%E6%96%87/admin/library/rescan ")
        );
        // Losing a POST response must lead to a GET of the same operation.
        for failure in [Vec::new(), response(503, "{}")] {
            let (a, first) = server(failure, Duration::ZERO);
            let (b, second) = server(response(200, &receipt.to_string()), Duration::ZERO);
            let recovered = FdbClient::new([a, b])
                .unwrap()
                .with_timeouts(Duration::from_secs(1), Duration::from_secs(2))
                .submit_management(&path)
                .unwrap();
            assert_eq!(recovered, receipt);
            assert!(first.join().unwrap().starts_with(b"POST "));
            let get = String::from_utf8(second.join().unwrap()).unwrap();
            assert!(
                get.starts_with("GET ") && get.contains(p.request["operation"].as_str().unwrap())
            );
        }
        let mut malformed = vec!["null".to_owned(), json!({"status":"succeeded"}).to_string()];
        for (field, bad) in [
            ("fingerprint", json!("0".repeat(64))),
            ("created_at_millis", json!(0)),
            ("owner_epoch", json!(5)),
            ("result", json!({})),
            ("extra", json!(true)),
            ("execution", json!({"phase":"confirmed"})),
        ] {
            let mut value = receipt.clone();
            value[field] = bad;
            malformed.push(value.to_string());
        }
        for body in malformed {
            let (address, worker) = server(response(202, &body), Duration::ZERO);
            assert!(matches!(
                FdbClient::new([address]).unwrap().submit_management(&path),
                Err(ClientError::Indeterminate(_))
            ));
            worker.join().unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
        let loaded = ManagementRequestFile::load(&path).unwrap();
        assert!(loaded.matches(&p.library, &ManagementIntent::LibraryRescan));
        p.request["change"]["force"] = json!(true);
        p.fingerprint = p.digest();
        assert!(p.validate().is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn move_checkpoint_pins_assignment_and_never_re_resolves_during_replay() {
        use super::super::tests::{response, server};
        let mut p = prepared();
        p.input = ManagementIntent::TapeMove {
            barcode: "TEST01L8".into(),
            destination: "homeslot".into(),
            pool_selector: None,
        };
        p.request = json!({"version":1,"library":p.library,"namespace":p.namespace,"epoch":1,"operation":Uuid::new_v4().to_string(),"change":{"kind":"media-move","barcode":"TEST01L8","destination":"homeslot","pool":null,"volume":null,"revision":null}});
        p.fingerprint = p.digest();
        let dir = dir();
        let path = dir.join("move.json");
        p.save_new(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let receipt = queued(&p);
        let (address, worker) = server(response(202, &receipt.to_string()), Duration::ZERO);
        assert_eq!(
            FdbClient::new([address])
                .unwrap()
                .submit_management(&path)
                .unwrap(),
            receipt
        );
        let raw = String::from_utf8(worker.join().unwrap()).unwrap();
        assert!(
            raw.starts_with("POST /libraries/LIB%20%E4%B8%AD%E6%96%87/admin/tapes/TEST01L8/move ")
        );
        assert!(raw.ends_with(&p.request.to_string()));
        let (address, worker) = server(response(202, "{}"), Duration::ZERO);
        assert!(matches!(
            FdbClient::new([address]).unwrap().submit_management(&path),
            Err(ClientError::Indeterminate(_))
        ));
        worker.join().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        for field in ["pool", "volume", "revision"] {
            let mut malformed = p.request.clone();
            malformed["change"].as_object_mut().unwrap().remove(field);
            let original = std::mem::replace(&mut p.request, malformed);
            p.fingerprint = p.digest();
            assert!(p.validate().is_err());
            p.request = original;
        }
        p.request["change"]["pool"] = json!(Uuid::new_v4().to_string());
        p.request["change"]["volume"] = json!(Uuid::new_v4().to_string());
        p.request["change"]["revision"] = json!(17);
        p.fingerprint = p.digest();
        p.validate().unwrap();
        let mut drift = p.input.clone();
        if let ManagementIntent::TapeMove {
            ref mut destination,
            ..
        } = drift
        {
            *destination = "ieslot".into();
        }
        assert!(!p.matches(&p.library, &drift));
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn checkpoint_survives_restart_without_overwrite_or_partial_file_repair() {
        use std::os::unix::fs::PermissionsExt;
        let dir = dir();
        let path = dir.join("request.json");
        let p = prepared();
        p.save_new(&path).unwrap();
        let loaded = ManagementRequestFile::load(&path).unwrap();
        assert_eq!(loaded.request, p.request);
        assert!(loaded.matches(&p.library, &p.input));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(prepared().save_new(&path).is_err());
        std::fs::write(&path, b"{\"version\":1").unwrap();
        assert!(ManagementRequestFile::load(&path).is_err());
        assert!(p.save_new(&path).is_err());
        std::fs::write(&path, vec![b' '; 16385]).unwrap();
        assert!(ManagementRequestFile::load(&path).is_err());
        std::os::unix::fs::symlink(&path, dir.join("symlink")).unwrap();
        assert!(ManagementRequestFile::load(&dir.join("symlink")).is_err());
        assert!(ManagementRequestFile::load(&dir).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn modified_checkpoint_parameters_and_malformed_receipts_cannot_manufacture_success() {
        let mut p = prepared();
        p.request["name"] = json!("other");
        assert!(p.validate().is_err());
        p.fingerprint = p.digest();
        assert!(p.validate().is_err());
        assert!(
            parsed(
                Response {
                    status: 200,
                    body: b"null".to_vec()
                },
                &[200]
            )
            .is_err()
        );
        assert!(
            parsed(
                Response {
                    status: 404,
                    body: b"{}".to_vec()
                },
                &[200]
            )
            .is_err()
        );
        assert!(patch("media_restriction", "L8").is_ok());
        assert!(patch("media_restriction", "lto8").is_err());
        assert!(patch("nodegroup", "all").is_err());
    }
    #[test]
    fn create_receipt_must_match_original_fields_and_time_without_changing_checkpoint() {
        use super::super::tests::{response, server};
        for field in [
            "created_at_millis",
            "created_at",
            "name",
            "file_limit",
            "policy",
        ] {
            let p = prepared();
            let dir = dir();
            let path = dir.join("request");
            p.save_new(&path).unwrap();
            let original = std::fs::read(&path).unwrap();
            let mut pool = json!({"id":p.request["id"],"name":p.request["name"],"library_serial":p.library,"revision":1,"file_limit":p.request["file_limit"],"created_at_millis":p.request["created_at_millis"],"created_at":chrono::DateTime::from_timestamp_millis(p.request["created_at_millis"].as_i64().unwrap()).unwrap().to_rfc3339_opts(chrono::SecondsFormat::Millis,true),"policy":defaults()});
            match field {
                "created_at_millis" => {
                    pool.as_object_mut().unwrap().remove(field);
                }
                "created_at" => pool[field] = json!("2026-01-01T00:00:00.000Z"),
                "name" => pool[field] = json!("other"),
                "file_limit" => pool[field] = json!(101),
                "policy" => pool[field]["mount_limit"] = json!(1),
                _ => unreachable!(),
            }
            let body =
                json!({"library_serial":p.library,"namespace":p.namespace,"pool":pool}).to_string();
            let (endpoint, request) = server(response(201, &body), Duration::ZERO);
            let result = FdbClient::new([endpoint])
                .unwrap()
                .with_timeouts(Duration::ZERO, Duration::from_secs(1))
                .submit_management(&path);
            assert!(
                matches!(result, Err(ClientError::Indeterminate(_))),
                "{field}: {result:?}"
            );
            request.join().unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), original);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
    #[test]
    fn oversize_mutation_response_queries_original_receipt() {
        use super::super::tests::{response, server};
        let p = prepared();
        let dir = dir();
        let path = dir.join("request");
        p.save_new(&path).unwrap();
        let pool = json!({"id":p.request["id"],"name":"归档","library_serial":p.library,"revision":1,"file_limit":100,"created_at_millis":p.request["created_at_millis"],"created_at":chrono::DateTime::from_timestamp_millis(p.request["created_at_millis"].as_i64().unwrap()).unwrap().to_rfc3339_opts(chrono::SecondsFormat::Millis,true),"policy":defaults()});
        let body =
            json!({"library_serial":p.library,"namespace":p.namespace,"created":true,"pool":pool})
                .to_string();

        let (a, ta) = server(
            b"HTTP/1.1 201 Created\r\nContent-Length: 999999999\r\nConnection: close\r\n\r\n"
                .to_vec(),
            Duration::ZERO,
        );
        let (b, tb) = server(response(200, &body), Duration::ZERO);
        let v = FdbClient::new([a, b])
            .unwrap()
            .with_timeouts(Duration::from_secs(2), Duration::from_secs(1))
            .submit_management(&path)
            .unwrap();
        assert_eq!(v["pool"]["id"], p.request["id"]);
        assert!(ta.join().unwrap().starts_with(b"POST "));
        let get = String::from_utf8(tb.join().unwrap()).unwrap();
        assert!(
            get.starts_with("GET ") && get.contains(p.request["id"].as_str().unwrap()),
            "{get}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn mutation_retries_keep_saved_identity_and_namespace_across_endpoints() {
        use super::super::tests::{response, server};
        let p = prepared();
        let dir = dir();
        let path = dir.join("request");
        p.save_new(&path).unwrap();
        let pool = json!({"id":p.request["id"],"name":"归档","library_serial":p.library,"revision":1,"file_limit":100,"created_at_millis":p.request["created_at_millis"],"created_at":chrono::DateTime::from_timestamp_millis(p.request["created_at_millis"].as_i64().unwrap()).unwrap().to_rfc3339_opts(chrono::SecondsFormat::Millis,true),"policy":defaults()});
        let body =
            json!({"library_serial":p.library,"namespace":p.namespace,"created":true,"pool":pool})
                .to_string();
        let (a, ta) = server(
            response(
                503,
                r#"{"error":"writer_route_unavailable","dispatched":false}"#,
            ),
            Duration::ZERO,
        );
        let (b, tb) = server(response(201, &body), Duration::ZERO);
        let result = FdbClient::new([a, b])
            .unwrap()
            .with_timeouts(Duration::from_secs(3), Duration::from_secs(1))
            .submit_management(&path)
            .unwrap();
        assert_eq!(result["pool"]["id"], p.request["id"]);
        let a = String::from_utf8(ta.join().unwrap()).unwrap();
        let b = String::from_utf8(tb.join().unwrap()).unwrap();
        assert_eq!(
            a.split_once("\r\n\r\n").unwrap().1,
            b.split_once("\r\n\r\n").unwrap().1
        );
        assert!(a.starts_with("POST /libraries/LIB%20%E4%B8%AD%E6%96%87/admin/pools HTTP/1.1"));
        assert!(a.contains(&format!("x-tapers-catalog-namespace: {}", p.namespace)));
        assert_eq!(
            ManagementRequestFile::load(&path).unwrap().request,
            p.request
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn malformed_success_receipts_are_unknown_without_changing_checkpoint() {
        use super::super::tests::{response, server};
        let p = prepared();
        let dir = dir();
        let path = dir.join("request");
        p.save_new(&path).unwrap();
        let original = std::fs::read(&path).unwrap();
        for (status,body) in [
            (204, String::new()),
            (202, "{}".to_owned()),
            (201, "null".to_owned()),
            (201, "bad JSON".to_owned()),
            (201, json!({"namespace":Uuid::new_v4().to_string(),"library_serial":p.library,"pool":{}})
                .to_string()),
        ] {
            let (address, worker) = server(response(status, &body), Duration::ZERO);
            let error = FdbClient::new([address])
                .unwrap()
                .submit_management(&path)
                .unwrap_err();
            assert!(matches!(error, ClientError::Indeterminate(_)), "{error}");
            let raw = String::from_utf8(worker.join().unwrap()).unwrap();
            assert!(raw.ends_with(&p.request.to_string()));
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn cancellation_with_a_lost_or_invalid_receipt_preserves_original_task_identity() {
        use super::super::tests::{response, server};
        let mut p = prepared();
        p.input = ManagementIntent::Set {
            selector: "归档".into(),
            attribute: "file_limit".into(),
            value: "101".into(),
        };
        p.request = json!({"version":1,"library":p.library,"namespace":p.namespace,"epoch":1,"operation":Uuid::new_v4().to_string(),"change":{"kind":"pool","id":Uuid::new_v4().to_string(),"revision":1,"patch":{"file_limit":101}}});
        p.fingerprint = p.digest();
        let dir = dir();
        let path = dir.join("request");
        p.save_new(&path).unwrap();
        let original = std::fs::read(&path).unwrap();
        let (address, worker) = server(response(200, "null"), Duration::ZERO);
        let result = FdbClient::new([address])
            .unwrap()
            .management_request_status(&path, true);
        assert!(matches!(result, Err(ClientError::Indeterminate(_))));
        let raw = String::from_utf8(worker.join().unwrap()).unwrap();
        assert!(raw.starts_with(&format!(
            "POST /libraries/LIB%20%E4%B8%AD%E6%96%87/admin/tasks/1/{}/cancel",
            p.request["operation"].as_str().unwrap()
        )));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        drop(listener);
        let result = FdbClient::new([address])
            .unwrap()
            .with_timeouts(Duration::from_millis(30), Duration::from_millis(20))
            .management_request_status(&path, true);
        assert!(matches!(result, Err(ClientError::Indeterminate(_))));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn unavailable_dependency_preserves_original_checkpoint_and_reports_unknown() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        drop(listener);
        let p = prepared();
        let dir = dir();
        let path = dir.join("request");
        p.save_new(&path).unwrap();
        let result = FdbClient::new([address])
            .unwrap()
            .with_timeouts(Duration::from_millis(30), Duration::from_millis(20))
            .submit_management(&path);
        assert!(matches!(result, Err(ClientError::Indeterminate(_))));
        assert_eq!(
            ManagementRequestFile::load(&path).unwrap().request,
            p.request
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}

mod requests;
pub use requests::PreparedManagementRequest;

#[cfg(test)]
#[test]
fn management_task_query_checks_original_unload_rejection() {
    use super::tests::{response, server};
    use sha2::{Digest, Sha256};
    let request = json!({"version":1,"library":"SIMLIB0001","namespace":Uuid::new_v4(),
        "epoch":1,"operation":Uuid::new_v4(),"change":{"kind":"media-move",
        "pool":null,"barcode":"T001L8","volume":null,"revision":null,"destination":"homeslot"}});
    let command = Uuid::new_v4();
    let mut task = json!({"version":1,"library_serial":request["library"],
        "namespace":request["namespace"],"epoch":request["epoch"],"operation":request["operation"],
        "request":request,"fingerprint":format!("{:x}", Sha256::digest(request.to_string().as_bytes())),
        "status":"running","owner_epoch":2,"created_at_millis":1,"completed_at_millis":null,
        "result":null,"execution":{"version":1,"phase":"unloading","error":"device_rejected",
            "plan":{"version":1,"barcode":"T001L8","captured_at":"2026-12-18T00:00:00Z",
                "map":{"transport_start":0,"transport_count":1,"storage_start":1001,"storage_count":4,
                    "ie_start":101,"ie_count":1,"dt_start":1,"dt_count":1},
                "source":{"address":1,"kind":"drive","drive_serial":"SIMDRV0000"},
                "destination":{"address":1001,"kind":"storage","drive_serial":null},"home_address":1001},
            "unload":{"claim":{"node":1,"round":2},"command":command,"volume":null,
                "writer_epoch":null,"settled":false},
            "unload_rejection":{"issuer":{"node":1,"round":2},"command":command,"status":2,
                "sense":[0x72,5,0x24,0,0,0,0,0]}}});
    let id = crate::management_task_id::ManagementTaskId::from_receipt(&task).unwrap();
    let query = |receipt: &Value| {
        let (endpoint, sent) = server(response(200, &receipt.to_string()), Duration::ZERO);
        let result = FdbClient::new([endpoint])
            .unwrap()
            .management_task_by_id(&id);
        assert!(sent.join().unwrap().starts_with(b"GET "));
        result
    };
    assert_eq!(query(&task).unwrap().as_ref(), Some(&task));
    // A successor can conclude the original command without rewriting its issuer.
    task["execution"]["unload"]["claim"] = json!({"node":2,"round":3});
    task["status"] = json!("failed");
    task["completed_at_millis"] = json!(2);
    task["owner_epoch"] = json!(3);
    task["result"] = json!({"effects":"device_rejected","unload_device_rejected":command});
    assert_eq!(query(&task).unwrap().as_ref(), Some(&task));
    for (path, invalid) in [
        ("/execution/unload_rejection/command", json!(Uuid::new_v4())),
        ("/execution/unload_rejection/issuer/round", json!(0)),
        ("/execution/unload_rejection/status", json!(0)),
        (
            "/execution/unload_rejection/sense",
            json!([0x73, 5, 0x24, 0, 0, 0, 0, 0]),
        ),
        ("/execution/unload/settled", json!(true)),
        ("/execution/unload/volume", json!(Uuid::new_v4())),
        ("/execution/unload/writer_epoch", json!(1u64 << 63)),
        ("/execution/unload/generation", json!(vec![7; 24])),
        ("/execution/plan/home_address", json!(1002)),
        ("/execution/plan/destination/address", json!(6000)),
        ("/execution/command", json!(Uuid::new_v4())),
        ("/execution/plan/source/kind", json!("storage")),
        ("/execution/plan/map/dt_count", json!(1001)),
        ("/execution/plan/captured_at", json!("invalid")),
        ("/execution/plan/source/drive_serial", json!("bad serial")),
        ("/result/unload_device_rejected", json!(Uuid::new_v4())),
    ] {
        let mut invalid_task = task.clone();
        let (parent, field) = path.rsplit_once('/').unwrap();
        invalid_task.pointer_mut(parent).unwrap()[field] = invalid;
        assert!(
            matches!(query(&invalid_task), Err(ClientError::Verification(_))),
            "{path}"
        );
    }
    let mut missing_proof = task.clone();
    missing_proof["execution"]
        .as_object_mut()
        .unwrap()
        .remove("unload_rejection");
    assert!(matches!(
        query(&missing_proof),
        Err(ClientError::Verification(_))
    ));
    missing_proof["result"]
        .as_object_mut()
        .unwrap()
        .remove("unload_device_rejected");
    assert!(matches!(
        query(&missing_proof),
        Err(ClientError::Verification(_))
    ));
    // Original queued receipts without a rejection remain valid.
    let mut queued = task;
    queued["status"] = json!("queued");
    queued["owner_epoch"] = json!(0);
    queued["completed_at_millis"] = Value::Null;
    queued["result"] = Value::Null;
    queued["execution"] = Value::Null;
    assert_eq!(query(&queued).unwrap().as_ref(), Some(&queued));
}
