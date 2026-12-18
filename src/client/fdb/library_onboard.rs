//! 物理带库在线纳管客户端与本地持久化请求文件。
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use nix::unistd::{UnlinkatFlags, unlinkat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::*;

const REQUEST_FILE_VERSION: u8 = 1;
const MAX_REQUEST_FILE_BYTES: usize = 16 * 1024;
const MAX_SERIAL_LEN: usize = 64;
const MAX_NAME_LEN: usize = 128;

fn request_parent(path: &Path) -> Result<(File, &OsStr)> {
    let raw = path.as_os_str().as_bytes();
    if raw.ends_with(b"/") || raw.ends_with(b"/.") {
        return Err(invalid("纳管请求文件路径须直接指向文件"));
    }
    let name = path
        .file_name()
        .ok_or_else(|| invalid("纳管请求文件名无效"))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok((
        OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY)
            .open(parent)?,
        name,
    ))
}

/// 物理带库在线纳管的规范请求文件。
///
/// 在发送 `PUT /admin/libraries/onboard/{operation}` 前生成并持久化，
/// 断网或结果未知时使用同一文件幂等重试或查询状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedLibraryOnboard {
    version: u8,
    operation: Uuid,
    namespace: Uuid,
    changer_serial: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    changer_target_port: Option<String>,
    fingerprint: String,
}

pub(super) fn validate_changer_serial(serial: &str) -> Result<()> {
    if serial.is_empty()
        || serial.len() > MAX_SERIAL_LEN
        || !serial
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(invalid(
            "changer_serial 必须仅含 1..64 个字母、数字、- 或 _",
        ));
    }
    Ok(())
}

fn validate_library_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed != name
        || trimmed.len() > MAX_NAME_LEN
        || trimmed.bytes().any(|b| b == 0 || b.is_ascii_control())
    {
        return Err(invalid(
            "带库名称不能为空、含首尾空白、控制字符或超过 128 字节",
        ));
    }
    Ok(())
}

fn normalize_target_port(port: &str) -> Result<String> {
    crate::scsi::inquiry::normalize_fc_target_port(port)
        .map_err(|_| invalid("changer_target_port 必须是有效的 FC WWPN"))
}

impl PreparedLibraryOnboard {
    pub fn new(
        changer_serial: impl Into<String>,
        name: Option<String>,
        changer_target_port: Option<String>,
    ) -> Result<Self> {
        Self::with_ids(
            Uuid::new_v4(),
            Uuid::new_v4(),
            changer_serial,
            name,
            changer_target_port,
        )
    }

    pub fn with_ids(
        operation: Uuid,
        namespace: Uuid,
        changer_serial: impl Into<String>,
        name: Option<String>,
        changer_target_port: Option<String>,
    ) -> Result<Self> {
        if operation.is_nil() {
            return Err(invalid("纳管 operation UUID 不能为 nil"));
        }
        if namespace.is_nil() {
            return Err(invalid("纳管 namespace UUID 不能为 nil"));
        }
        let changer_serial = changer_serial.into();
        validate_changer_serial(&changer_serial)?;
        if let Some(ref label) = name {
            validate_library_name(label)?;
        }
        let changer_target_port = changer_target_port
            .as_deref()
            .map(normalize_target_port)
            .transpose()?;

        let mut prepared = Self {
            version: REQUEST_FILE_VERSION,
            operation,
            namespace,
            changer_serial,
            name,
            changer_target_port,
            fingerprint: String::new(),
        };
        prepared.fingerprint = prepared.digest();
        Ok(prepared)
    }

    pub fn operation(&self) -> Uuid {
        self.operation
    }

    pub fn namespace(&self) -> Uuid {
        self.namespace
    }

    pub fn changer_serial(&self) -> &str {
        &self.changer_serial
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn changer_target_port(&self) -> Option<&str> {
        self.changer_target_port.as_deref()
    }

    /// 构造 `PUT /admin/libraries/onboard/{operation}` 的规范 JSON 请求体。
    pub fn request_body(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("version".into(), json!(self.version));
        obj.insert("changer_serial".into(), json!(self.changer_serial));
        obj.insert("namespace".into(), json!(self.namespace.to_string()));
        if let Some(ref name) = self.name {
            obj.insert("name".into(), json!(name));
        }
        if let Some(ref port) = self.changer_target_port {
            obj.insert("changer_target_port".into(), json!(port));
        }
        Value::Object(obj)
    }

    fn digest(&self) -> String {
        let mut payload = json!({
            "version": self.version,
            "operation": self.operation.to_string(),
            "namespace": self.namespace.to_string(),
            "changer_serial": self.changer_serial,
        });
        if let Some(ref name) = self.name {
            payload["name"] = json!(name);
        }
        if let Some(ref port) = self.changer_target_port {
            payload["changer_target_port"] = json!(port);
        }
        format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&payload).expect("JSON serializes"))
        )
    }

    fn validate(&self) -> Result<()> {
        if self.version != REQUEST_FILE_VERSION {
            return Err(invalid("纳管请求文件版本无效"));
        }
        if self.operation.is_nil() || self.namespace.is_nil() {
            return Err(invalid("纳管请求文件 UUID 不能为 nil"));
        }
        validate_changer_serial(&self.changer_serial)?;
        if let Some(ref label) = self.name {
            validate_library_name(label)?;
        }
        if let Some(ref port) = self.changer_target_port {
            let normalized = normalize_target_port(port)?;
            if normalized != *port {
                return Err(invalid("纳管请求文件 changer_target_port 必须已规范化"));
            }
        }
        if self.fingerprint != self.digest() {
            return Err(invalid("纳管请求文件校验和不符"));
        }
        Ok(())
    }

    /// 持久化新请求文件（目标已存在或为符号链接时拒绝覆盖）。
    pub fn save_new(&self, path: &Path) -> Result<()> {
        self.save_new_with(path, File::sync_all, File::sync_all)
    }

    fn save_new_with(
        &self,
        path: &Path,
        sync_file: impl FnOnce(&File) -> std::io::Result<()>,
        sync_parent: impl FnOnce(&File) -> std::io::Result<()>,
    ) -> Result<()> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).expect("JSON serializes");
        let (parent, name) = request_parent(path)?;
        let draft = format!(".ltfs-onboard-{}.tmp", Uuid::new_v4());
        let draft = OsStr::new(&draft);
        let mut file = upload_state::open_file(
            &parent,
            draft,
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL,
            Mode::from_bits_truncate(0o600),
        )?;
        let published = (|| {
            file.write_all(&bytes)?;
            sync_file(&file)?;
            upload_state::publish(&parent, draft, name)
        })();
        if published.is_err() {
            use std::os::fd::AsRawFd;
            let _ = unlinkat(Some(parent.as_raw_fd()), draft, UnlinkatFlags::NoRemoveDir);
        }
        published?;
        sync_parent(&parent)?;
        Ok(())
    }

    /// 读取并校验纳管请求文件，用于只读查询。
    pub fn load(path: &Path) -> Result<Self> {
        let (parent, name) = request_parent(path)?;
        let file = upload_state::open_file(&parent, name, OFlag::O_RDONLY, Mode::empty())?;
        Self::load_file(&file)
    }

    /// 在重试提交前核验并同步原请求文件及父目录。
    fn load_for_submit(path: &Path) -> Result<Self> {
        Self::load_for_submit_with(path, File::sync_all, File::sync_all)
    }

    fn load_for_submit_with(
        path: &Path,
        sync_file: impl FnOnce(&File) -> std::io::Result<()>,
        sync_parent: impl FnOnce(&File) -> std::io::Result<()>,
    ) -> Result<Self> {
        let (parent, name) = request_parent(path)?;
        let file = upload_state::open_file(&parent, name, OFlag::O_RDONLY, Mode::empty())?;
        let request = Self::load_file(&file)?;
        sync_file(&file)?;
        sync_parent(&parent)?;
        Ok(request)
    }

    fn load_file(mut file: &File) -> Result<Self> {
        if !file.metadata()?.is_file() {
            return Err(invalid("纳管请求文件必须是普通文件"));
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take((MAX_REQUEST_FILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_REQUEST_FILE_BYTES {
            return Err(invalid("纳管请求文件超过 16KiB"));
        }
        let request: Self =
            serde_json::from_slice(&bytes).map_err(|_| invalid("纳管请求文件格式损坏"))?;
        if serde_json::to_vec(&request).expect("JSON serializes") != bytes {
            return Err(invalid("纳管请求文件编码不是原始规范格式"));
        }
        request.validate()?;
        Ok(request)
    }
}

fn verify_onboard_receipt(
    value: &Value,
    expected_operation: Uuid,
    expected_request: Option<&PreparedLibraryOnboard>,
) -> Result<()> {
    if !value.is_object() {
        return Err(ClientError::Verification("纳管回执不是 JSON 对象".into()));
    }
    if value["operation"] != expected_operation.to_string() {
        return Err(ClientError::Verification(
            "纳管回执 operation 与原请求不符".into(),
        ));
    }
    let serial = value["changer_serial"]
        .as_str()
        .ok_or_else(|| ClientError::Verification("纳管回执缺少 changer_serial".into()))?;
    if serial.is_empty() {
        return Err(ClientError::Verification(
            "纳管回执 changer_serial 不能为空".into(),
        ));
    }
    let ns_str = value["namespace"]
        .as_str()
        .ok_or_else(|| ClientError::Verification("纳管回执缺少 namespace".into()))?;
    let ns = Uuid::parse_str(ns_str)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == ns_str)
        .ok_or_else(|| ClientError::Verification("纳管回执 namespace UUID 无效".into()))?;
    if !matches!(
        value["phase"].as_str(),
        Some("onboarding" | "blocked" | "online")
    ) {
        return Err(ClientError::Verification("纳管回执 phase 状态无效".into()));
    }
    if !value["drive_serials"].is_array()
        || value["drive_serials"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|item| !item.is_string()))
    {
        return Err(ClientError::Verification(
            "纳管回执 drive_serials 字段无效".into(),
        ));
    }
    if value["updated_at_millis"].as_u64().is_none() {
        return Err(ClientError::Verification(
            "纳管回执缺少 updated_at_millis".into(),
        ));
    }
    if let Some(req) = expected_request {
        if serial != req.changer_serial() || ns != req.namespace() {
            return Err(ClientError::Verification(
                "纳管回执与原请求的带库或命名空间不符".into(),
            ));
        }
        if value["name"] != json!(req.name()) {
            return Err(ClientError::Verification(
                "纳管回执带库名称与原请求不符".into(),
            ));
        }
        if value["requested_changer_target_port"] != json!(req.changer_target_port()) {
            return Err(ClientError::Verification(
                "纳管回执原请求的 FC 目标端口不符".into(),
            ));
        }
        if let Some(port) = req.changer_target_port()
            && value["changer_target_port"].as_str() != Some(port)
        {
            return Err(ClientError::Verification(
                "纳管回执 FC 目标端口与原请求不符".into(),
            ));
        }
    }
    Ok(())
}

impl FdbClient {
    /// 提交或幂等重试物理带库在线纳管（`PUT /admin/libraries/onboard/{operation}`）。
    ///
    /// 调用前须先将 `PreparedLibraryOnboard` 持久化到本地文件；若网络中断导致结果未定，
    /// 返回 `ClientError::Indeterminate`，可使用同一文件幂等重试或查询状态。
    pub fn onboard_library(&self, request: &PreparedLibraryOnboard) -> Result<Value> {
        request.validate()?;
        let path = format!("/admin/libraries/onboard/{}", request.operation());
        let body = serde_json::to_vec(&request.request_body()).expect("JSON serializes");
        let indeterminate = || {
            ClientError::Indeterminate(
                "物理带库纳管提交结果未定；请保留原请求文件并使用 --request 重试或查询状态".into(),
            )
        };
        let uncertain = std::cell::Cell::new(false);
        let response = self
            .retry_request_tracking(
                "PUT",
                &path,
                Some(&body),
                &[("Content-Type", "application/json")],
                |response| response.status != 404,
                &uncertain,
            )
            .map_err(|err| match err {
                ClientError::NoLeader(_) | ClientError::Io(_) => indeterminate(),
                other => other,
            })?;
        if response.status == 404 {
            return Err(indeterminate());
        }
        if uncertain.get() && (400..500).contains(&response.status) {
            if let Ok(Some(receipt)) = self.onboard_library_status_for_request(request) {
                return Ok(receipt);
            }
            return Err(indeterminate());
        }
        if !matches!(response.status, 200 | 202) {
            return Err(if (200..300).contains(&response.status) {
                ClientError::Verification(format!(
                    "物理带库纳管响应状态码 {} 与协议不符",
                    response.status
                ))
            } else {
                rejected(response)
            });
        }
        let value = response.json();
        verify_onboard_receipt(&value, request.operation(), Some(request))?;
        Ok(value)
    }

    /// 从已持久化的本地请求文件加载并提交/重试物理带库在线纳管。
    pub fn onboard_library_saved(&self, path: &Path) -> Result<Value> {
        let request = PreparedLibraryOnboard::load_for_submit(path)?;
        self.onboard_library(&request)
    }

    /// 按 `operation` UUID 查询物理带库在线纳管状态（`GET /admin/libraries/onboard/{operation}`）。
    ///
    /// 只有服务端的 `onboard_not_found` 回执表示操作不存在。
    pub fn onboard_library_status(&self, operation: Uuid) -> Result<Option<Value>> {
        self.onboard_library_status_checked(operation, None)
    }

    /// 查询原纳管请求的状态，并核对回执与原请求的完整身份。
    pub fn onboard_library_status_for_request(
        &self,
        request: &PreparedLibraryOnboard,
    ) -> Result<Option<Value>> {
        request.validate()?;
        self.onboard_library_status_checked(request.operation(), Some(request))
    }

    fn onboard_library_status_checked(
        &self,
        operation: Uuid,
        request: Option<&PreparedLibraryOnboard>,
    ) -> Result<Option<Value>> {
        if operation.is_nil() {
            return Err(invalid("纳管 operation UUID 不能为 nil"));
        }
        let path = format!("/admin/libraries/onboard/{operation}");
        let missing_operation = |response: &Response| {
            response.status == 404 && response.json()["error"] == "onboard_not_found"
        };
        let response = self.retry_request_accepting("GET", &path, None, &[], |response| {
            response.status != 404 || missing_operation(response)
        })?;
        if response.status == 404 {
            return if missing_operation(&response) {
                Ok(None)
            } else {
                Err(ClientError::NoLeader(
                    "当前端点未提供物理带库纳管状态接口，操作结果尚未确认".into(),
                ))
            };
        }
        if response.status != 200 {
            return Err(if (200..300).contains(&response.status) {
                ClientError::Verification(format!(
                    "物理带库纳管状态查询响应码 {} 与协议不符",
                    response.status
                ))
            } else {
                rejected(response)
            });
        }
        let value = response.json();
        verify_onboard_receipt(&value, operation, request)?;
        Ok(Some(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn prepared_onboard_validates_normalizes_and_persists_without_overwrite() {
        let req = PreparedLibraryOnboard::new(
            "CH-01",
            Some("Main Library".into()),
            Some("500507630F001111".into()),
        )
        .unwrap();
        assert!(!req.operation().is_nil());
        assert!(!req.namespace().is_nil());
        assert_eq!(req.changer_serial(), "CH-01");
        assert_eq!(req.name(), Some("Main Library"));
        assert_eq!(req.changer_target_port(), Some("0x500507630f001111"));
        assert_eq!(
            req.request_body(),
            json!({
                "version": 1,
                "changer_serial": "CH-01",
                "namespace": req.namespace().to_string(),
                "name": "Main Library",
                "changer_target_port": "0x500507630f001111",
            })
        );

        let root = std::env::temp_dir().join(format!("fdb-onboard-req-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let path = root.join("onboard.json");

        req.save_new(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let loaded = PreparedLibraryOnboard::load(&path).unwrap();
        assert_eq!(loaded, req);
        for suffix in ["/", "/."] {
            let aliased = root.join(format!("onboard.json{suffix}"));
            assert!(PreparedLibraryOnboard::load_for_submit(&aliased).is_err());
            assert!(req.save_new(&aliased).is_err());
        }

        // Refuses overwrite on existing file
        assert!(req.save_new(&path).is_err());

        // Refuses symlinks on load and save_new
        let link = root.join("link.json");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(PreparedLibraryOnboard::load(&link).is_err());
        assert!(req.save_new(&link).is_err());

        // Tampered file fails fingerprint verification
        let mut tampered: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        tampered["changer_serial"] = json!("CH-99");
        fs::write(&path, serde_json::to_vec(&tampered).unwrap()).unwrap();
        assert!(PreparedLibraryOnboard::load(&path).is_err());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prepared_onboard_rejects_invalid_inputs() {
        assert!(PreparedLibraryOnboard::new("", None, None).is_err());
        assert!(PreparedLibraryOnboard::new("BAD/SERIAL", None, None).is_err());
        assert!(PreparedLibraryOnboard::new("CH-01", Some("  spaced ".into()), None).is_err());
        assert!(PreparedLibraryOnboard::new("CH-01", Some("".into()), None).is_err());
        assert!(PreparedLibraryOnboard::new("CH-01", None, Some("not-a-wwpn".into())).is_err());
        assert!(
            PreparedLibraryOnboard::with_ids(Uuid::nil(), Uuid::new_v4(), "CH-01", None, None)
                .is_err()
        );
        assert!(
            PreparedLibraryOnboard::with_ids(Uuid::new_v4(), Uuid::nil(), "CH-01", None, None)
                .is_err()
        );
    }

    #[test]
    fn concurrent_onboard_retry_waits_for_a_published_and_synced_request() {
        use std::net::TcpListener;
        use std::sync::mpsc;

        let root = std::env::temp_dir().join(format!("fdb-onboard-sync-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let path = root.join("onboard.json");
        let req = PreparedLibraryOnboard::new("CH-01", None, None).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let client = FdbClient::new([listener.local_addr().unwrap().to_string()]).unwrap();
        let sync_error = || std::io::Error::other("模拟纳管请求同步失败");
        let assert_no_http = || {
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
            )
        };

        std::thread::scope(|scope| {
            let (paused, ready) = mpsc::channel();
            let (resume, wait) = mpsc::channel();
            let writer = scope.spawn(|| {
                req.save_new_with(
                    &path,
                    move |_| {
                        paused.send(()).unwrap();
                        wait.recv().unwrap();
                        Err(sync_error())
                    },
                    File::sync_all,
                )
            });
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
            let attempt = client.onboard_library_saved(&path);
            resume.send(()).unwrap();
            assert!(attempt.is_err());
            assert!(writer.join().unwrap().is_err());
        });
        assert_no_http();
        assert!(!path.exists());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);

        assert!(
            req.save_new_with(&path, File::sync_all, |_| Err(sync_error()))
                .is_err()
        );
        assert_eq!(PreparedLibraryOnboard::load(&path).unwrap(), req);
        let attempt = PreparedLibraryOnboard::load_for_submit_with(&path, File::sync_all, |_| {
            Err(sync_error())
        })
        .and_then(|request| client.onboard_library(&request));
        assert!(attempt.is_err());
        assert_no_http();
        assert_eq!(PreparedLibraryOnboard::load_for_submit(&path).unwrap(), req);
        fs::remove_dir_all(root).unwrap();
    }

    fn sample_receipt(req: &PreparedLibraryOnboard, phase: &str, reason: Option<&str>) -> Value {
        let mut obj = json!({
            "operation": req.operation().to_string(),
            "changer_serial": req.changer_serial(),
            "namespace": req.namespace().to_string(),
            "drive_serials": ["DR-1", "DR-2"],
            "phase": phase,
            "updated_at_millis": 1_700_000_000_000u64,
        });
        if let Some(name) = req.name() {
            obj["name"] = json!(name);
        }
        if let Some(port) = req.changer_target_port() {
            obj["changer_target_port"] = json!(port);
            obj["requested_changer_target_port"] = json!(port);
        }
        if let Some(reason) = reason {
            obj["reason"] = json!(reason);
        }
        obj
    }

    #[test]
    fn onboard_library_submits_put_and_handles_202_200_4xx_verification_and_indeterminate() {
        let req = PreparedLibraryOnboard::new(
            "CH-01",
            Some("Archive".into()),
            Some("0x500507630f001111".into()),
        )
        .unwrap();
        let expected_path = format!("/admin/libraries/onboard/{}", req.operation());

        // 202 Accepted (onboarding)
        let body = sample_receipt(&req, "onboarding", None).to_string();
        let (addr, server) =
            super::super::tests::server(super::super::tests::response(202, &body), Duration::ZERO);
        let client = FdbClient::new([addr]).unwrap();
        let receipt = client.onboard_library(&req).unwrap();
        let raw = String::from_utf8(server.join().unwrap()).unwrap();
        assert!(raw.starts_with(&format!("PUT {expected_path} HTTP/1.1")));
        let sent_body: Value = serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(sent_body, req.request_body());
        assert_eq!(receipt["phase"], "onboarding");

        // 202 Accepted (blocked)
        let body = sample_receipt(&req, "blocked", Some("raft_replicate_failed")).to_string();
        let (addr, server) =
            super::super::tests::server(super::super::tests::response(202, &body), Duration::ZERO);
        let receipt = FdbClient::new([addr])
            .unwrap()
            .onboard_library(&req)
            .unwrap();
        server.join().unwrap();
        assert_eq!(receipt["phase"], "blocked");
        assert_eq!(receipt["reason"], "raft_replicate_failed");

        // 200 OK (online)
        let body = sample_receipt(&req, "online", None).to_string();
        let (addr, server) =
            super::super::tests::server(super::super::tests::response(200, &body), Duration::ZERO);
        let receipt = FdbClient::new([addr])
            .unwrap()
            .onboard_library(&req)
            .unwrap();
        server.join().unwrap();
        assert_eq!(receipt["phase"], "online");

        // 412 Precondition Failed -> ClientError::Rejected
        let (addr, server) = super::super::tests::server(
            super::super::tests::response(
                412,
                r#"{"error":"preflight_failed","detail":"PR occupied"}"#,
            ),
            Duration::ZERO,
        );
        let err = FdbClient::new([addr])
            .unwrap()
            .onboard_library(&req)
            .unwrap_err();
        server.join().unwrap();
        assert!(matches!(err, ClientError::Rejected { status: 412, .. }));

        // Mismatched receipt -> ClientError::Verification
        let mut forged = sample_receipt(&req, "online", None);
        forged["changer_serial"] = json!("CH-OTHER");
        let (addr, server) = super::super::tests::server(
            super::super::tests::response(200, &forged.to_string()),
            Duration::ZERO,
        );
        let err = FdbClient::new([addr])
            .unwrap()
            .onboard_library(&req)
            .unwrap_err();
        server.join().unwrap();
        assert!(matches!(err, ClientError::Verification(_)));

        // Unreachable endpoint -> ClientError::Indeterminate
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead.local_addr().unwrap().to_string();
        drop(dead);
        let err = FdbClient::new([dead_addr])
            .unwrap()
            .with_timeouts(Duration::ZERO, Duration::from_secs(1))
            .onboard_library(&req)
            .unwrap_err();
        assert!(matches!(err, ClientError::Indeterminate(_)));
    }

    #[test]
    fn onboard_library_status_queries_get_and_handles_200_404_and_validation() {
        let req = PreparedLibraryOnboard::new("CH-02", None, None).unwrap();
        let expected_path = format!("/admin/libraries/onboard/{}", req.operation());

        // 200 OK (blocked)
        let body = sample_receipt(&req, "blocked", Some("Raft replication timed out")).to_string();
        let (addr, server) =
            super::super::tests::server(super::super::tests::response(200, &body), Duration::ZERO);
        let got = FdbClient::new([addr])
            .unwrap()
            .onboard_library_status(req.operation())
            .unwrap()
            .unwrap();
        let raw = String::from_utf8(server.join().unwrap()).unwrap();
        assert!(raw.starts_with(&format!("GET {expected_path} HTTP/1.1")));
        assert_eq!(got["phase"], "blocked");
        assert_eq!(got["reason"], "Raft replication timed out");

        // 404 Not Found -> Ok(None)
        let (addr, server) = super::super::tests::server(
            super::super::tests::response(404, r#"{"error":"onboard_not_found"}"#),
            Duration::ZERO,
        );
        let got = FdbClient::new([addr])
            .unwrap()
            .onboard_library_status(req.operation())
            .unwrap();
        server.join().unwrap();
        assert!(got.is_none());

        // Nil UUID rejected before network
        let err = FdbClient::new(["127.0.0.1:1"])
            .unwrap()
            .onboard_library_status(Uuid::nil())
            .unwrap_err();
        assert!(matches!(err, ClientError::Io(_)));
    }

    #[test]
    fn lost_onboard_put_reply_and_generic_404_preserve_original_operation() {
        use super::super::tests::{response, server};

        let request = PreparedLibraryOnboard::new("CH-LOST-PUT", None, None).unwrap();
        let path = format!(
            "PUT /admin/libraries/onboard/{} HTTP/1.1",
            request.operation()
        );
        let body = serde_json::to_vec(&request.request_body()).unwrap();
        for has_owner in [false, true] {
            let (first_address, first) = server(Vec::new(), Duration::ZERO);
            let (other_address, other) = server(response(404, "route not found"), Duration::ZERO);
            let mut addresses = vec![first_address, other_address];
            let owner = has_owner.then(|| {
                let receipt = sample_receipt(&request, "online", None).to_string();
                let (address, server) = server(response(200, &receipt), Duration::ZERO);
                addresses.push(address);
                server
            });
            let client = FdbClient::new(addresses)
                .unwrap()
                .with_timeouts(Duration::ZERO, Duration::from_secs(4));
            let result = client.onboard_library(&request);
            if has_owner {
                let receipt = result.unwrap();
                assert_eq!(receipt["operation"], request.operation().to_string());
                assert_eq!(receipt["phase"], "online");
            } else {
                assert!(
                    matches!(result, Err(ClientError::Indeterminate(message)) if message.contains("--request"))
                );
            }
            for peer in [Some(first), Some(other), owner].into_iter().flatten() {
                let captured = peer.join().unwrap();
                assert!(captured.starts_with(path.as_bytes()));
                let header_end = captured
                    .windows(4)
                    .position(|part| part == b"\r\n\r\n")
                    .unwrap();
                assert_eq!(&captured[header_end + 4..], body);
            }
        }
    }

    #[test]
    fn onboard_preflight_rejection_after_timed_out_put_checks_the_original_receipt() {
        use super::super::tests::{response, server};
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::mpsc;

        fn read_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(raw) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = raw.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            (request, body)
        }

        let request = PreparedLibraryOnboard::new("CH-TIMED-OUT", None, None).unwrap();
        let rejection = response(412, r#"{"error":"preflight_failed"}"#);
        let (address, first) = server(rejection.clone(), Duration::ZERO);
        let direct = FdbClient::new([address]).unwrap().onboard_library(&request);
        assert!(matches!(
            direct,
            Err(ClientError::Rejected { status: 412, .. })
        ));
        first.join().unwrap();

        for online in [false, true] {
            let a = TcpListener::bind("127.0.0.1:0").unwrap();
            let b = TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoints = [
                a.local_addr().unwrap().to_string(),
                b.local_addr().unwrap().to_string(),
            ];
            let (publish, finish) = mpsc::channel();
            let a = std::thread::spawn(move || {
                let mut stream = a.accept().unwrap().0;
                let put = read_request(&mut stream);
                drop(a);
                // A's durable commit may occur only after B's status query.
                finish.recv_timeout(Duration::from_secs(4)).unwrap();
                put
            });
            let rejected = rejection.clone();
            let status = if online {
                response(200, &sample_receipt(&request, "online", None).to_string())
            } else {
                response(404, r#"{"error":"onboard_not_found"}"#)
            };
            let b = std::thread::spawn(move || {
                let mut stream = b.accept().unwrap().0;
                let put = read_request(&mut stream);
                stream.write_all(&rejected).unwrap();
                let mut stream = b.accept().unwrap().0;
                let get = read_request(&mut stream);
                stream.write_all(&status).unwrap();
                publish.send(()).unwrap();
                (put, get)
            });
            let result = FdbClient::new(endpoints)
                .unwrap()
                .with_timeouts(Duration::from_secs(3), Duration::from_millis(150))
                .onboard_library(&request);
            if online {
                assert_eq!(result.unwrap()["phase"], "online");
            } else {
                assert!(matches!(result, Err(ClientError::Indeterminate(_))));
            }
            let (put_a, body_a) = a.join().unwrap();
            let ((put_b, body_b), (get_b, _)) = b.join().unwrap();
            let path = format!("/admin/libraries/onboard/{}", request.operation());
            assert_eq!(put_a, format!("PUT {path} HTTP/1.1\r\n"));
            assert_eq!(put_a, put_b);
            assert_eq!(body_a, body_b);
            assert_eq!(get_b, format!("GET {path} HTTP/1.1\r\n"));
        }
    }
}
