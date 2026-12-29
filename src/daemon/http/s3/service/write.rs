//! S3 content writes use the same fenced FDB upload and node-mutation ledgers.
use super::*;
use crate::managed_catalog::{
    ActiveUploadSpec, FilesystemNodeTaskKind, FilesystemNodeTaskState, NodeMutation,
    NodeMutationRequest, NodeMutationSpec, PublishOutcome, ReadCatalogFence,
};
use http_body_util::BodyExt;
use std::sync::{Mutex, Weak};
use tokio::io::AsyncWriteExt;

type PrefixKey = (Uuid, Uuid, String);

#[derive(Default)]
pub(super) struct ParentWrites {
    prefixes: Mutex<HashMap<PrefixKey, Weak<ParentWritesInPrefix>>>,
}

// Only queued S3 requests retain their observed IDs. The FDB reservation
// remains authoritative for device admission and recovery across owner loss.
#[derive(Default)]
struct ParentWritesInPrefix {
    turn: tokio::sync::Mutex<()>,
    participants: Mutex<Vec<Weak<ParentWrite>>>,
}

struct ParentWrite {
    parent: String,
    published: Mutex<BTreeMap<String, Uuid>>,
}

impl ParentWrites {
    fn join(
        &self,
        namespace: Uuid,
        pool: Uuid,
        parent: &str,
    ) -> (Arc<ParentWritesInPrefix>, Arc<ParentWrite>) {
        let first = parent
            .trim_start_matches('/')
            .split('/')
            .next()
            .expect("first component");
        let key = (namespace, pool, first.to_owned());
        let prefix = {
            let mut prefixes = self.prefixes.lock().unwrap_or_else(|e| e.into_inner());
            prefixes.retain(|_, prefix| prefix.strong_count() != 0);
            let entry = prefixes.entry(key).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let prefix = Arc::new(ParentWritesInPrefix::default());
                *entry = Arc::downgrade(&prefix);
                prefix
            })
        };
        let write = Arc::new(ParentWrite {
            parent: parent.to_owned(),
            published: Mutex::new(BTreeMap::new()),
        });
        {
            let mut participants = prefix
                .participants
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            participants.retain(|write| write.strong_count() != 0);
            participants.push(Arc::downgrade(&write));
        }
        (prefix, write)
    }
}

impl ParentWritesInPrefix {
    fn published(&self, directories: Vec<(String, Uuid)>) {
        for write in self
            .participants
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(Weak::upgrade)
        {
            let mut pins = write.published.lock().unwrap_or_else(|e| e.into_inner());
            for (path, id) in &directories {
                if write.parent == *path
                    || write
                        .parent
                        .strip_prefix(path)
                        .is_some_and(|suffix| suffix.starts_with('/'))
                {
                    pins.entry(path.clone()).or_insert(*id);
                }
            }
        }
    }
}

fn invalid(reason: &str) -> S3Error {
    S3Error::new(400, "InvalidArgument", reason)
}
fn conflict() -> S3Error {
    S3Error::new(
        409,
        "ConditionalRequestConflict",
        "操作期间对象身份或版本已改变",
    )
}
fn precondition() -> S3Error {
    S3Error::new(412, "PreconditionFailed", "对象不满足写入条件")
}

pub(super) fn validate(req: &Request, q: &BTreeMap<String, String>) -> S3Result<()> {
    if q.keys().any(|key| key != "x-id") {
        return Err(S3Error::new(
            501,
            "NotImplemented",
            "对象写入不支持此查询参数",
        ));
    }
    for name in req.headers().keys() {
        if req.headers().get_all(name).iter().count() != 1 {
            return Err(invalid("对象写入请求头重复"));
        }
    }
    if [
        header::RANGE,
        header::CONTENT_RANGE,
        header::IF_MODIFIED_SINCE,
        header::IF_UNMODIFIED_SINCE,
    ]
    .iter()
    .any(|name| req.headers().contains_key(name))
    {
        return Err(S3Error::new(
            501,
            "NotImplemented",
            "对象写入不支持 Range 或时间条件",
        ));
    }
    if let Some(value) = header_text(req.headers(), "if-none-match")?
        && (req.method() != "PUT" || value != "*")
    {
        return Err(invalid("写入仅支持 PUT If-None-Match: *"));
    }
    if let Some(value) = header_text(req.headers(), "if-match")?
        && value != "*"
        && !(value.len() >= 2
            && value.starts_with('"')
            && value.ends_with('"')
            && !value[1..value.len() - 1].contains(['"', ',']))
    {
        return Err(invalid("If-Match 必须为单个强 ETag 或 *"));
    }
    Ok(())
}

pub(super) async fn route_new_file(
    s: &FdbS3,
    serial: &str,
    pool: Uuid,
    path: &str,
) -> S3Result<bool> {
    let before = resolve(s, serial, pool, path).await?;
    Ok(file_version(before.as_ref(), serial, pool)?.is_none())
}

async fn resolve(
    s: &FdbS3,
    serial: &str,
    pool: Uuid,
    path: &str,
) -> S3Result<Option<ResolvedPath>> {
    let path =
        crate::managed_catalog::pool_catalog_path(pool, path.as_bytes()).map_err(catalog_error)?;
    s.catalog
        .resolve_active_metadata_for_route(serial, &path, s.routes[serial])
        .await
        .map_err(catalog_error)
}
fn file_version(
    value: Option<&ResolvedPath>,
    serial: &str,
    pool: Uuid,
) -> S3Result<Option<(Uuid, u64)>> {
    match value {
        None => Ok(None),
        Some(ResolvedPath::File {
            id,
            head,
            copy,
            placement,
            ..
        }) if placement.pool_id == pool
            && placement.library_serial == serial
            && !copy.media.as_ref().is_some_and(|m| m.native_symlink) =>
        {
            Ok(Some((*id, head.version)))
        }
        _ => Err(S3Error::new(
            409,
            "InvalidObjectState",
            "对象写入仅接受本池普通文件",
        )),
    }
}
pub(super) fn conditions(
    headers: &HeaderMap,
    namespace: Uuid,
    current: Option<(Uuid, u64)>,
) -> S3Result<()> {
    let etag = current.map(|(id, version)| tag(namespace, id, version));
    if header_text(headers, "if-none-match")? == Some("*") && current.is_some() {
        return Err(precondition());
    }
    if let Some(value) = header_text(headers, "if-match")?
        && etag
            .as_deref()
            .is_none_or(|tag| value != "*" && value != tag)
    {
        return Err(precondition());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn mutation(
    s: &FdbS3,
    serial: &str,
    pool: Uuid,
    path: &str,
    round: u64,
    change: NodeMutation,
    original: Option<(Uuid, u64)>,
) -> S3Result<()> {
    let route = s.routes[serial];
    let spec = NodeMutationSpec {
        pool,
        operation: Uuid::new_v4(),
        path: path.into(),
        expected_version: original.map(|(_, version)| version),
        mutation: change,
    };
    let time = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    let request = s
        .catalog
        .prepare_node_mutation_request(serial, route, round, &spec, &time)
        .await
        .map_err(|error| match error {
            CatalogError::Invalid(_) => conflict(),
            error => catalog_error(error),
        })?;
    if original.is_some_and(|(id, _)| request.context().node != id) {
        return Err(conflict());
    }
    s.catalog
        .queue_node_mutation_request(route, round, &request, 8 << 20)
        .await
        .map_err(catalog_error)?;
    wait_mutation(s, serial, &request).await
}
async fn wait_mutation(s: &FdbS3, serial: &str, request: &NodeMutationRequest) -> S3Result<()> {
    let c = request.context();
    let timeout = s.gateway.wait_timeout;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let status = s
            .catalog
            .node_mutation_task_status(serial, s.routes[serial], c.request_epoch, c.operation)
            .await
            .map_err(catalog_error)?
            .ok_or_else(|| unavailable("原对象修改任务缺失"))?;
        if status.task.kind != FilesystemNodeTaskKind::SingleNode
            || status.task.fingerprint != request.fingerprint()
        {
            return Err(unavailable("原对象修改任务身份不符"));
        }
        match status.task.state {
            FilesystemNodeTaskState::Completed => {
                if status.outcome.as_ref().is_none_or(|outcome| {
                    outcome.node != c.node
                        || outcome.deleted != matches!(request.mutation(), NodeMutation::Unlink)
                }) {
                    return Err(unavailable("原对象修改缺少匹配的完成回执"));
                }
                return Ok(());
            }
            FilesystemNodeTaskState::Rejected => return Err(conflict()),
            FilesystemNodeTaskState::Cancelled => {
                return Err(S3Error::new(409, "OperationAborted", "原对象修改已取消"));
            }
            _ => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(S3Error::new(
                504,
                "RequestTimeout",
                format!(
                    "原修改任务结果未定：{}:{}:{}",
                    c.namespace, c.request_epoch, c.operation
                ),
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}
#[derive(Clone)]
struct UploadHeaders {
    length: u64,
    md5: Option<Vec<u8>>,
    sha: Option<[u8; 32]>,
    checksum: UploadChecksum,
    saved: BTreeMap<String, String>,
}

fn require_metadata_budget(saved: &BTreeMap<String, String>) -> S3Result<()> {
    if saved.len() > 128 || serde_json::to_vec(saved).expect("string map").len() > 8192 {
        return Err(S3Error::new(400, "MetadataTooLarge", "对象元数据超过预算"));
    }
    Ok(())
}

// Validate locally before consuming an admission slot. The original
// request carries these bounded values through routing, never its body.
pub(super) fn preflight(req: &mut Request, max_bytes: u64) -> S3Result<()> {
    let headers = UploadHeaders::parse(req.headers())?;
    if matches!(headers.checksum, UploadChecksum::Crc32(_)) {
        // Both stored checksum fields have fixed Base64 lengths. Measure
        // their exact JSON cost without binding a provisional digest.
        let mut preview = headers.saved.clone();
        headers.checksum.save_crc32(&mut preview, &[0; 32]);
        require_metadata_budget(&preview)?;
    }
    if headers.length > max_bytes.min(crate::managed_catalog::MAX_DEFERRED_UPLOAD_BYTES) {
        return Err(S3Error::new(413, "EntityTooLarge", "上传超过本地暂存预算"));
    }
    req.extensions_mut().insert(headers);
    Ok(())
}

pub(super) fn upload_length(req: &Request) -> S3Result<u64> {
    match req.extensions().get::<UploadHeaders>() {
        Some(headers) => Ok(headers.length),
        None => Ok(UploadHeaders::parse(req.headers())?.length),
    }
}

impl UploadHeaders {
    fn take(req: &mut Request) -> S3Result<Self> {
        match req.extensions_mut().remove::<Self>() {
            Some(headers) => Ok(headers),
            None => Self::parse(req.headers()),
        }
    }

    fn parse(headers: &HeaderMap) -> S3Result<Self> {
        let length = header_text(headers, "content-length")?
            .ok_or_else(|| {
                S3Error::new(411, "MissingContentLength", "上传必须提供 Content-Length")
            })?
            .parse()
            .map_err(|_| invalid("Content-Length 无效"))?;
        let decode = |name: &str, length| -> S3Result<Option<Vec<u8>>> {
            header_text(headers, name)?
                .map(|v| {
                    STANDARD
                        .decode(v)
                        .ok()
                        .filter(|b| b.len() == length)
                        .ok_or_else(|| S3Error::new(400, "InvalidDigest", "上传摘要格式无效"))
                })
                .transpose()
        };
        let md5 = decode("content-md5", 16)?;
        let checksum = UploadChecksum::parse(headers)?;
        let sha = header_text(headers, "x-amz-content-sha256")?
            .filter(|v| *v != "UNSIGNED-PAYLOAD")
            .map(|text| {
                if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(S3Error::new(400, "InvalidDigest", "SHA-256 无效"));
                }
                let mut digest = [0; 32];
                for (offset, byte) in digest.iter_mut().enumerate() {
                    *byte = u8::from_str_radix(&text[offset * 2..offset * 2 + 2], 16)
                        .map_err(|_| invalid("SHA-256 无效"))?;
                }
                Ok(digest)
            })
            .transpose()?;
        if let (Some(digest), UploadChecksum::Sha256(other)) = (sha, checksum)
            && digest != other
        {
            return Err(S3Error::new(400, "BadDigest", "上传 SHA-256 声明不一致"));
        }
        if sha.is_none() && !matches!(checksum, UploadChecksum::Sha256(_)) {
            return Err(S3Error::new(
                400,
                "InvalidDigest",
                "上传必须预声明整文件 SHA-256",
            ));
        }
        let declared = sha.or(match checksum {
            UploadChecksum::Sha256(digest) => Some(digest),
            _ => None,
        });
        if length == 0 && declared != Some(<[u8; 32]>::from(Sha256::digest([]))) {
            return Err(S3Error::new(400, "BadDigest", "空对象 SHA-256 无效"));
        }
        let mut saved = BTreeMap::new();
        for (name, value) in headers {
            if name.as_str().starts_with("x-amz-meta-")
                || matches!(
                    name.as_str(),
                    "content-type"
                        | "content-encoding"
                        | "content-language"
                        | "content-disposition"
                        | "cache-control"
                        | "expires"
                )
            {
                saved.insert(
                    name.to_string(),
                    value
                        .to_str()
                        .map_err(|_| invalid("对象元数据不是有效文本"))?
                        .to_owned(),
                );
            }
        }
        require_metadata_budget(&saved)?;
        Ok(Self {
            length,
            md5,
            sha,
            checksum,
            saved,
        })
    }
}

/// The direct path is admitted with a declared SHA-256 and an exact supported
/// length. The consumer receives EOF only after HTTP verification.
pub(super) struct DirectUpload {
    destination: crate::daemon::executor::write_queue::RecordDestination,
    headers: UploadHeaders,
    pub(super) digest: [u8; 32],
    request: Request,
}

pub(super) fn direct_request(req: Request, max_bytes: u64) -> S3Result<DirectUpload> {
    stream_request(req, max_bytes)
}

// Ordinary and replica writes permit a final short record, released only
// after EOF verification.
fn stream_request(mut req: Request, max_bytes: u64) -> S3Result<DirectUpload> {
    let mut headers = UploadHeaders::take(&mut req)?;
    if headers.length > max_bytes.min(crate::managed_catalog::MAX_DEFERRED_UPLOAD_BYTES) {
        return Err(S3Error::new(413, "EntityTooLarge", "上传超过正文布局范围"));
    }
    let sha_checksum = match headers.checksum {
        UploadChecksum::Sha256(digest) => Some(digest),
        _ => None,
    };
    let Some(digest) = headers.sha.or(sha_checksum) else {
        return Err(S3Error::new(
            400,
            "InvalidDigest",
            "上传必须预声明整文件 SHA-256",
        ));
    };
    if headers.length == 0 && digest != <[u8; 32]>::from(Sha256::digest([])) {
        return Err(S3Error::new(400, "BadDigest", "空对象 SHA-256 无效"));
    }
    headers.checksum.save_crc32(&mut headers.saved, &digest);
    require_metadata_budget(&headers.saved)?;
    use crate::daemon::executor::write_queue::RecordDestination;
    Ok(DirectUpload {
        destination: if headers
            .length
            .is_multiple_of(crate::tape::commands::BATCH_RECORD_BYTES as u64)
        {
            RecordDestination::WholeRecords
        } else {
            RecordDestination::Drive(headers.length)
        },
        headers,
        digest,
        request: req,
    })
}

impl DirectUpload {
    pub(super) fn length(&self) -> u64 {
        self.headers.length
    }

    pub(super) fn checksum(&self) -> UploadChecksum {
        self.headers.checksum
    }

    pub(super) fn saved(&self) -> &BTreeMap<String, String> {
        &self.headers.saved
    }

    pub(super) fn into_request(self) -> Request {
        self.request
    }

    async fn pump(
        self,
        sender: crate::daemon::executor::write_queue::DirectSender,
    ) -> S3Result<()> {
        let output = &sender;
        self.pump_records(move |record| async move {
            output
                .send_chunk(record)
                .await
                .map_err(|_| unavailable("写驱已停止接收正文"))
        })
        .await?;
        sender
            .finish()
            .await
            .map_err(|_| unavailable("写驱已停止接收正文"))
    }

    pub(super) async fn pump_records<F, Fut>(self, mut send: F) -> S3Result<()>
    where
        F: FnMut(crate::daemon::executor::write_queue::DirectRecord) -> Fut + Send,
        Fut: std::future::Future<Output = S3Result<()>> + Send,
    {
        let mut body = self.request.into_body();
        use crate::daemon::executor::write_queue::DirectRecord;
        let mut block = DirectRecord::default();
        let mut remaining = self.headers.length;
        let mut sha = Sha256::new();
        let mut md5 = self.headers.md5.as_ref().map(|_| Md5::new());
        let mut crc32 = crc32fast::Hasher::new();
        while let Some(frame) = body.frame().await {
            let mut data = frame
                .map_err(|error| S3Error::new(400, "IncompleteBody", error.to_string()))?
                .into_data()
                .map_err(|_| invalid("不支持上传 trailer"))?;
            remaining = remaining
                .checked_sub(data.len() as u64)
                .ok_or_else(|| invalid("正文超过 Content-Length"))?;
            sha.update(&data);
            if let Some(hash) = &mut md5 {
                hash.update(&data);
            }
            if matches!(self.headers.checksum, UploadChecksum::Crc32(_)) {
                crc32.update(&data);
            }
            while !data.is_empty() {
                if let Some(record) = block
                    .take_ready(&mut data, remaining, self.destination)
                    .map_err(|_| unavailable("上传缓冲分配失败"))?
                {
                    send(record).await?;
                }
            }
        }
        if remaining != 0 {
            return Err(S3Error::new(
                400,
                "IncompleteBody",
                "正文短于 Content-Length",
            ));
        }
        if <[u8; 32]>::from(sha.finalize()) != self.digest
            || md5
                .is_some_and(|hash| self.headers.md5.as_deref() != Some(hash.finalize().as_slice()))
            || !self
                .headers
                .checksum
                .matches(&self.digest, crc32.finalize())
        {
            return Err(S3Error::new(400, "BadDigest", "上传正文摘要不匹配"));
        }
        if !block.is_empty() {
            send(block).await?;
        }
        Ok(())
    }
}

pub(super) struct StagedUpload {
    pub file: std::fs::File,
    pub length: u64,
}

pub(super) async fn stage(
    context: &RuntimeContext,
    storage: crate::daemon::media_read::ReadStorageBudget,
    mut req: Request,
) -> S3Result<StagedUpload> {
    let mut headers = UploadHeaders::take(&mut req)?;
    if headers.length > storage.download_bytes {
        return Err(S3Error::new(413, "EntityTooLarge", "上传超过本地暂存预算"));
    }
    let file = crate::local_read_storage::volatile_upload_file(headers.length, storage)
        .map_err(|err| unavailable(format!("上传内存缓冲不可用：{err}")))?;
    let mut file = tokio::fs::File::from_std(file);
    let mut body = req.into_body();
    let mut length = 0u64;
    let mut sha = Sha256::new();
    let mut md5 = Md5::new();
    let mut crc32 = crc32fast::Hasher::new();
    let deadline = tokio::time::Instant::now() + context.wait_timeout;
    while let Some(frame) = tokio::time::timeout_at(deadline, body.frame())
        .await
        .map_err(|_| S3Error::new(408, "RequestTimeout", "上传正文超时"))?
    {
        let data = frame
            .map_err(|err| S3Error::new(400, "IncompleteBody", err.to_string()))?
            .into_data()
            .map_err(|_| invalid("不支持上传 trailer"))?;
        length = length
            .checked_add(data.len() as u64)
            .ok_or_else(|| invalid("上传长度溢出"))?;
        if length > headers.length {
            return Err(invalid("正文超过 Content-Length"));
        }
        sha.update(&data);
        md5.update(&data);
        if matches!(headers.checksum, UploadChecksum::Crc32(_)) {
            crc32.update(&data);
        }
        file.write_all(&data)
            .await
            .map_err(|err| unavailable(err.to_string()))?;
    }
    if length != headers.length {
        return Err(S3Error::new(
            400,
            "IncompleteBody",
            "正文短于 Content-Length",
        ));
    }
    let digest: [u8; 32] = sha.finalize().into();
    let md5 = md5.finalize();
    if headers.md5.as_deref().is_some_and(|v| v != md5.as_slice())
        || headers.sha.is_some_and(|v| v != digest)
        || !headers.checksum.matches(&digest, crc32.finalize())
    {
        return Err(S3Error::new(400, "BadDigest", "上传正文摘要不匹配"));
    }
    headers.checksum.save_crc32(&mut headers.saved, &digest);
    require_metadata_budget(&headers.saved)?;
    file.flush()
        .await
        .map_err(|err| unavailable(err.to_string()))?;
    let file = file.into_std().await;
    Ok(StagedUpload { file, length })
}

#[derive(Clone, Copy)]
pub(super) struct PutOwner<'a> {
    pub(super) context: &'a Arc<RuntimeContext>,
    pub(super) epoch: u64,
    pub(super) drive: &'a DriveReadOwner,
    pub(super) barcode: &'a str,
}

impl<'a> PutOwner<'a> {
    fn fence(self) -> ReadCatalogFence<'a> {
        if self.epoch == 0 {
            ReadCatalogFence::Drive(self.drive)
        } else {
            ReadCatalogFence::Writing(self.epoch, self.barcode)
        }
    }

    pub(super) async fn activate(mut self, s: &FdbS3, serial: &str) -> S3Result<Self> {
        let owner = self.drive;
        if let Some(epoch) = s
            .catalog
            .current_volume_writer(serial, s.routes[serial], owner)
            .await
            .map_err(catalog_error)?
        {
            self.epoch = epoch;
            return Ok(self);
        }
        let admission = crate::daemon::executor::DeviceActivityAdmission::begin_on_route(
            &s.catalog,
            serial,
            s.routes[serial],
            owner,
        )
        .await
        .map_err(catalog_error)?;
        let context = self.context.clone();
        let (round, volume) = (owner.claim.round, owner.volume);
        let epoch = tokio::task::spawn_blocking(move || {
            admission.run(|| {
                context.execute(|reply| ExecRequest::ClaimLoadedWriter {
                    round,
                    volume,
                    reply,
                })
            })
        })
        .await
        .map_err(|e| unavailable(e.to_string()))?
        .map_err(|e| unavailable(e.to_string()))?;
        self.epoch = epoch;
        Ok(self)
    }

    async fn check(self, s: &FdbS3, serial: &str) -> S3Result<()> {
        let drive = self.drive;
        if local_round(self.context) != Some(drive.claim.round) {
            return Err(unavailable("目标写驱的多数派许可已失效"));
        }
        s.catalog
            .require_volume_writer(serial, s.routes[serial], self.epoch, drive.volume)
            .await
            .map_err(catalog_error)
    }
}

/// A caller-supplied operation fixes all logical PUT input before routing.
pub(super) fn operation_identity(
    req: &Request,
    serial: &str,
    pool: Uuid,
    path: &str,
) -> S3Result<Option<(Uuid, [u8; 32])>> {
    let Some(operation) = supplied_upload_operation(req.headers(), "上传操作 UUID 无效")?
    else {
        return Ok(None);
    };
    let headers = UploadHeaders::parse(req.headers())?;
    let input = serde_json::to_vec(&(
        serial,
        pool,
        path,
        headers.length,
        headers.sha,
        headers.md5,
        headers.checksum.header(),
        headers.saved,
        header_text(req.headers(), "if-match")?,
        header_text(req.headers(), "if-none-match")?,
    ))
    .map_err(|_| invalid("上传原操作身份编码失败"))?;
    Ok(Some((
        operation,
        Sha256::new()
            .chain_update(b"tape-rs/s3-original-put/1")
            .chain_update(input)
            .finalize()
            .into(),
    )))
}

fn replay_error(error: CatalogError) -> S3Error {
    if matches!(error.domain(), CatalogError::IdempotencyMismatch) {
        S3Error::new(409, "OperationAborted", error.to_string())
    } else {
        catalog_error(error)
    }
}

pub(super) async fn original_upload(
    s: &FdbS3,
    serial: &str,
    identity: Option<(Uuid, [u8; 32])>,
) -> S3Result<Option<crate::managed_catalog::ActiveFileRequest>> {
    let Some((operation, fingerprint)) = identity else {
        return Ok(None);
    };
    s.catalog
        .s3_original_upload(serial, s.routes[serial], operation, fingerprint)
        .await
        .map_err(replay_error)
}

pub(super) async fn original_response(
    s: &FdbS3,
    serial: &str,
    request: &crate::managed_catalog::ActiveFileRequest,
    headers: &HeaderMap,
) -> S3Result<Option<Response>> {
    use crate::managed_catalog::ActiveUploadProgress;
    let outcome = s
        .catalog
        .active_upload_progress(request, s.routes[serial])
        .await
        .map_err(replay_error)?;
    let wire = http::upload::encode_intent(request).map_err(invalid)?;
    Ok(match outcome {
        ActiveUploadProgress::Ready => None,
        ActiveUploadProgress::Pending => Some(with_upload_identity(
            S3Error::new(504, "RequestTimeout", "原 S3 上传结果未定，等待恢复").response(false),
            wire,
        )),
        ActiveUploadProgress::Terminal(PublishOutcome::AlreadyApplied(version)) => {
            let checksum = UploadHeaders::parse(headers)?.checksum;
            Some(put_response(
                request.namespace,
                request.file_id,
                version,
                checksum,
                wire,
            ))
        }
        ActiveUploadProgress::Terminal(outcome) => Some(with_upload_identity(
            S3Error::new(409, "OperationAborted", format!("原上传终态：{outcome:?}"))
                .response(false),
            wire,
        )),
    })
}

pub(super) async fn put(
    s: &FdbS3,
    serial: &str,
    pool: Uuid,
    path: &str,
    owner: PutOwner<'_>,
    req: Request,
) -> S3Result<Response> {
    let arrived = std::time::Instant::now();
    let deadline = tokio::time::Instant::now() + owner.context.wait_timeout;
    let identity = operation_identity(&req, serial, pool, path)?;
    let replay = original_upload(s, serial, identity).await?;
    let route = s.routes[serial];
    let original = if let Some(request) = replay.as_ref() {
        if let Some(response) = original_response(s, serial, request, req.headers()).await? {
            return Ok(response);
        }
        request
            .expected_version
            .map(|version| (request.file_id, version))
    } else {
        let before = resolve(s, serial, pool, path).await?;
        let original = file_version(before.as_ref(), serial, pool)?;
        conditions(req.headers(), route.route.namespace, original)?;
        original
    };
    let if_absent = req.headers().contains_key(header::IF_NONE_MATCH);
    let parent = path.rsplit_once('/').expect("absolute path").0;
    // Register before reading the ancestry, so another PUT publishing during
    // body intake can hand off the exact directory IDs to this request.
    let nested = if replay.is_none() && original.is_none() && !parent.is_empty() {
        let (prefix, waiting) = s.parent_writes.join(route.route.namespace, pool, parent);
        let anchor = s
            .catalog
            .s3_upload_parent_anchor(route, serial, owner.fence(), pool, parent)
            .await
            .map_err(catalog_error)?;
        Some((prefix, waiting, anchor))
    } else {
        None
    };
    use crate::daemon::executor::write_queue::WriteBody;
    let operation = identity
        .map(|(operation, _)| operation)
        .unwrap_or_else(Uuid::new_v4);
    let mut input = stream_request(req, s.storage.download_bytes)?;
    let (body, sender) = WriteBody::try_stream().map_err(|error| unavailable(error.to_string()))?;
    let length = input.headers.length;
    // Only this ordinary drive path uses owned prefetch buffers. Replica
    // fanout continues using the destination selected by direct_request.
    input.destination = crate::daemon::executor::write_queue::RecordDestination::Drive(length);
    let digest = input.digest;
    let md5 = input.headers.md5.as_ref().map(|bytes| {
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    });
    let checksum = input.headers.checksum;
    let saved = std::mem::take(&mut input.headers.saved);
    let mut pump = Some(input.pump(sender));
    let _turn = match &nested {
        Some((prefix, _, (path, _))) if path != parent => Some(
            tokio::time::timeout_at(deadline, prefix.turn.lock())
                .await
                .map_err(|_| S3Error::new(504, "RequestTimeout", "等待共享父目录发布超时"))?,
        ),
        _ => None,
    };
    if _turn.is_some() && tokio::time::Instant::now() >= deadline {
        return Err(S3Error::new(
            504,
            "RequestTimeout",
            "等待共享父目录发布超时",
        ));
    }
    let owner = owner.activate(s, serial).await?;
    owner.check(s, serial).await?;
    let admission = crate::daemon::executor::DeviceActivityAdmission::begin_on_route(
        &s.catalog,
        serial,
        s.routes[serial],
        owner.drive,
    )
    .await
    .map_err(catalog_error)?;
    let spec = ActiveUploadSpec {
        pool_id: pool,
        path: path.as_bytes().to_vec(),
        operation_id: operation,
        expected_version: original.map(|(_, v)| v),
        size: length,
        digest: ContentDigest::Sha256(digest),
    };
    let plan = if let Some((_, waiting, anchor)) = &nested {
        let mut pins = waiting
            .published
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        pins.insert(anchor.0.clone(), anchor.1);
        let plan = s
            .catalog
            .plan_s3_upload_parents(route, serial, owner.fence(), &spec, &pins)
            .await
            .map_err(|error| match error.domain() {
                CatalogError::Invalid(_) => conflict(),
                _ => catalog_error(error),
            })?;
        Some(plan)
    } else {
        None
    };
    let planned_parent = plan.as_ref().map(|(parent, _)| *parent);
    let created_parents = plan.as_ref().is_some_and(|(_, dirs)| !dirs.is_empty());
    let prepared = async {
        if let Some(request) = replay {
            if request.barcode.as_deref() != Some(owner.barcode) {
                return Err(unavailable("原 S3 上传目标卷未装载"));
            }
            return Ok((None, request));
        }
        if planned_parent.is_some() && if_absent && resolve(s, serial, pool, path).await?.is_some()
        {
            return Err(precondition());
        }
        let intent = s
            .catalog
            .prepare_active_upload(serial, route, owner.epoch, owner.barcode, &spec)
            .await
            .map_err(|error| match error.domain() {
                CatalogError::Invalid(_) => conflict(),
                _ => catalog_error(error),
            })?;
        if original.is_some_and(|(id, _)| id != intent.file_id)
            || planned_parent.is_some_and(|parent| parent != intent.parent)
        {
            return Err(conflict());
        }
        let request = intent.request();
        let mut xattrs = Vec::new();
        if let Some(md5) = md5 {
            xattrs.push(Xattr {
                key: XATTR_MD5.into(),
                value: md5,
                base64: false,
            });
        }
        xattrs.push(Xattr {
            key: HEADERS_XATTR.into(),
            value: STANDARD.encode(serde_json::to_vec(&saved).expect("string map")),
            base64: true,
        });
        let metadata = FileMetadata::replacement(xattrs);
        if let Some((_, fingerprint)) = identity {
            s.catalog
                .remember_s3_upload_operation(route, owner.epoch, &request, &metadata, fingerprint)
                .await
                .map_err(replay_error)?;
        } else {
            s.catalog
                .remember_s3_upload_metadata(route, owner.epoch, &request, &metadata)
                .await
                .map_err(catalog_error)?;
        }
        Ok((Some(intent), request))
    }
    .await;
    let (intent, request) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            if identity.is_none()
                && created_parents
                && let Err(cleanup) = s
                    .catalog
                    .discard_unsubmitted_s3_parents(
                        s.routes[serial],
                        serial,
                        owner.fence(),
                        operation,
                    )
                    .await
            {
                log::warn!("清理未送交写入线程的 S3 目录计划 {operation}：{cleanup}");
            }
            return Err(error);
        }
    };
    let original_wire = http::upload::encode_intent(&request).map_err(invalid)?;
    let independent = original.is_none() && parent.is_empty();
    let short = length > 0 && length < crate::tape::commands::BATCH_RECORD_BYTES as u64;
    // The replay branch did not execute logical_upload_at again. Check the
    // exact request's current root and private parent plan before allowing a
    // shared physical record, even for a recovered original operation.
    let shared_short = independent
        && short
        && s.catalog
            .independent_short_root_upload(route, &request)
            .await
            .map_err(catalog_error)?;
    let arrival = crate::daemon::executor::write_queue::WriteArrival {
        independent,
        parent_plan_free: if short {
            shared_short
        } else {
            independent && request.parent_path == b"/" && request.operation_id == operation
        },
        at: arrived,
    };
    let library = owner.context.clone();
    let file_id = request.file_id;
    let namespace = request.namespace;
    let original_status = format!(
        "{}:{}:{}",
        namespace, request.request_epoch, request.operation_id
    );
    if shared_short {
        // The single short record and verified EOF fit the original two-slot
        // intake window. Do not occupy the drive waiting for a slow HTTP body
        // or dispatch it before the queue can prove the final record.
        let receive = pump.take().expect("pending short intake");
        let input = tokio::time::timeout_at(deadline, receive)
            .await
            .unwrap_or_else(|_| Err(S3Error::new(408, "RequestTimeout", "上传正文超时")));
        if let Err(error) = input {
            return Ok(upload_failure_response(
                Err(error),
                &ReadError::Failed("短记录正文未完整接收".into()),
                "写带前已拒绝",
                &original_status,
                original_wire,
            ));
        }
        owner.check(s, serial).await?;
    }
    let (round, epoch) = (owner.drive.claim.round, owner.epoch);
    let mut writer = tokio::task::spawn_blocking(move || {
        admission.run(|| {
            library.execute(|reply| ExecRequest::WriteLoadedDrive {
                round,
                epoch,
                intent: Box::new(request),
                body,
                queue: arrival,
                reply,
            })
        })
    });
    let (input, result) = if let Some(pump) = pump {
        tokio::select! {
            biased;
            input = tokio::time::timeout_at(deadline, pump) => {
                let input = input.unwrap_or_else(|_| Err(S3Error::new(408, "RequestTimeout", "上传正文超时")));
                (input, writer.await)
            }
            result = &mut writer => (Err(unavailable("写驱提前结束接收")), result),
        }
    } else {
        (Ok(()), writer.await)
    };
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            return Ok(upload_failure_response(
                input,
                &ReadError::Lost(error.to_string()),
                "结果未确认",
                &original_status,
                original_wire,
            ));
        }
    };
    let version = match result {
        Ok(version) => {
            if input.is_err() {
                return Ok(upload_failure_response(
                    input,
                    &ReadError::Lost("写带回执已返回但正文终态未确认".into()),
                    "结果未确认",
                    &original_status,
                    original_wire,
                ));
            }
            log::info!(
                "直接上传正文已发布 volume={} operation={} bytes={}",
                owner.drive.volume,
                operation,
                length
            );
            version
        }
        Err(err) => {
            let mut outcome = if err == ReadError::Deferred {
                "等待原目标卷重新装载"
            } else {
                "结果未确认"
            };
            if identity.is_none()
                && created_parents
                && let Some(intent) = intent.as_ref()
                && matches!(err, ReadError::Failed(_) | ReadError::Busy(_))
            {
                match s
                    .catalog
                    .discard_rejected_s3_parents(route, owner.epoch, intent)
                    .await
                {
                    Ok(true) => outcome = "写带前已拒绝",
                    Ok(false) => {}
                    Err(cleanup) => log::warn!("清理已拒绝的 S3 目录计划 {operation}：{cleanup}"),
                }
            }
            if matches!(err, ReadError::Failed(_) | ReadError::Busy(_)) {
                outcome = "写带前已拒绝";
            }
            return Ok(upload_failure_response(
                input,
                &err,
                outcome,
                &original_status,
                original_wire,
            ));
        }
    };
    if let Some(((prefix, _, _), (_, dirs))) = nested.as_ref().zip(plan) {
        prefix.published(dirs);
    }
    Ok(put_response(
        namespace,
        file_id,
        version,
        checksum,
        original_wire,
    ))
}

fn put_response(
    namespace: Uuid,
    file_id: Uuid,
    version: u64,
    checksum: UploadChecksum,
    original_wire: String,
) -> Response {
    let mut response = xml_response(200, "", true);
    response.headers_mut().insert(
        header::ETAG,
        tag(namespace, file_id, version).parse().expect("ETag"),
    );
    if let Some((name, value)) = checksum.header() {
        response
            .headers_mut()
            .insert(name, value.parse().expect("digest"));
    }
    with_upload_identity(response, original_wire)
}

fn upload_failure_response(
    input: S3Result<()>,
    error: &ReadError,
    outcome: &str,
    identity: &str,
    wire: String,
) -> Response {
    let failure = match input {
        Err(mut failure) if (400..500).contains(&failure.status) => {
            if matches!(error, ReadError::Lost(_)) {
                failure
                    .message
                    .push_str(&format!("。原上传 {identity} 结果未确认，原尝试待恢复"));
            }
            failure
        }
        _ => unavailable(format!("原上传 {identity} {outcome}：{error}")),
    };
    with_upload_identity(failure.response(false), wire)
}

fn with_upload_identity(mut response: Response, encoded: String) -> Response {
    response
        .headers_mut()
        .insert("x-tapers-fdb-write", encoded.parse().expect("Base64URL"));
    response
}

pub(super) async fn delete_on_drive(
    s: &FdbS3,
    serial: &str,
    pool: Uuid,
    path: &str,
    req: Request,
) -> S3Result<Response> {
    let before = resolve(s, serial, pool, path).await?;
    let current = file_version(before.as_ref(), serial, pool)?;
    let route = s.routes[serial];
    conditions(req.headers(), route.route.namespace, current)?;
    rename::empty_body(req, s.gateway.wait_timeout).await?;
    if let Some(original) = current {
        mutation(
            s,
            serial,
            pool,
            path,
            route.initial_owner_epoch,
            NodeMutation::Unlink,
            Some(original),
        )
        .await?;
    }
    Ok(xml_response(204, "", true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_unknown_result_retains_original_identity_even_on_bad_digest() {
        let response = upload_failure_response(
            Err(S3Error::new(400, "BadDigest", "invalid body")),
            &ReadError::Lost("device stopped".into()),
            "结果未确认",
            "namespace:1:operation",
            "original-wire".into(),
        );
        assert_eq!(response.status(), 400);
        assert_eq!(response.headers()["x-tapers-fdb-write"], "original-wire");
        let body = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        let message = std::str::from_utf8(&body).unwrap();
        assert!(message.contains("namespace:1:operation") && message.contains("结果未确认"));
    }

    #[tokio::test]
    async fn direct_put_keeps_http_frames_until_the_aligned_reader_consumes_them() {
        use crate::daemon::executor::write_queue::WriteBody;
        use bytes::Bytes;
        use std::io::Read;
        let block = crate::tape::commands::BATCH_RECORD_BYTES;
        for native in [false, true] {
            let data = Bytes::from(vec![0x52; block]);
            let digest: [u8; 32] = Sha256::digest(&data).into();
            let frames = [
                data.slice(..51),
                data.slice(51..block - 7),
                data.slice(block - 7..),
            ];
            let http_body = Body::from_stream(futures_util::stream::iter(
                frames.into_iter().map(Ok::<_, std::io::Error>),
            ));
            let (body, sender) = WriteBody::stream();
            if native {
                http::upload::receive_stream(
                    http_body,
                    sender,
                    block as u64,
                    digest,
                    std::time::Duration::from_secs(5),
                )
                .await
                .unwrap();
            } else {
                let req = Request::builder()
                    .header("content-length", block)
                    .header("x-amz-content-sha256", http::upload::hex(&digest))
                    .body(http_body)
                    .unwrap();
                let input = stream_request(req, u64::MAX).unwrap();
                input.pump(sender).await.unwrap();
            }
            // The HTTP body has been dropped and the drive is still idle.
            // Buffer ownership is observable from the input, without inspecting a queue.
            assert!(!data.is_unique(), "premature copy of the network frames");
            let WriteBody::Stream(source) = body else {
                unreachable!()
            };
            let received = tokio::task::spawn_blocking(move || {
                let mut reader = source.open().unwrap();
                let mut output = Vec::new();
                reader.read_to_end(&mut output).unwrap();
                output
            })
            .await
            .unwrap();
            assert_eq!(received, data);
            assert!(data.is_unique(), "input retained after completion");
        }
    }

    #[tokio::test]
    async fn fragmented_tail_holds_http_pages_and_waits_for_verified_eof() {
        use crate::daemon::executor::write_queue::WriteBody;
        use bytes::Bytes;
        use std::io::Read;
        let block = crate::tape::commands::BATCH_RECORD_BYTES;
        let data = vec![0x53; block + 129];
        for valid in [false, true] {
            let pages = std::sync::Arc::new(
                (0..129)
                    .map(|_| Bytes::from(vec![0x53; 4096]))
                    .collect::<Vec<_>>(),
            );
            let (body, sender) = WriteBody::stream();
            let source = pages.clone();
            let frames = std::iter::once(Bytes::from(vec![0x53; block]))
                .chain((0..129).map(move |n| source[n].slice(..1)));
            let stream = futures_util::stream::iter(frames.map(Ok::<_, std::io::Error>));
            let sha = if valid {
                format!("{:x}", Sha256::digest(&data))
            } else {
                "00".repeat(32)
            };
            let req = Request::builder()
                .header("content-length", data.len())
                .header("x-amz-content-sha256", sha)
                .body(Body::from_stream(stream))
                .unwrap();
            let input = stream_request(req, u64::MAX).unwrap();
            let pump = input.pump(sender);
            tokio::pin!(pump);
            // A stalled drive bounds outstanding page references. Keep
            // real HTTP slices, not a separate copy of the fragmented tail.
            assert!(futures_util::poll!(&mut pump).is_pending());
            let held = pages.iter().filter(|p| !p.is_unique()).count();
            assert!((1..=128).contains(&held), "held {held} HTTP pages");
            let (consumed, prefix) = tokio::sync::oneshot::channel();
            let read = tokio::task::spawn_blocking(move || {
                let WriteBody::Stream(body) = body else {
                    unreachable!()
                };
                let (mut reader, first) = body.open_transfer().unwrap();
                assert!(first.is_none());
                let mut bytes = vec![0; block];
                reader.read_exact(&mut bytes).unwrap();
                consumed.send(()).unwrap();
                let mut tail = [0; 129];
                let result = reader.read(&mut tail);
                if let Ok(n) = result {
                    bytes.extend_from_slice(&tail[..n]);
                    // Keep receiving until the producer sends verified EOF.
                    assert_eq!(reader.read(&mut tail).unwrap(), 0);
                }
                (result, bytes)
            });
            prefix.await.unwrap();
            let pumped = pump.await;
            let (result, bytes) = read.await.unwrap();
            if valid {
                pumped.unwrap();
                assert_eq!(result.unwrap(), 129);
                assert_eq!(bytes, data);
            } else {
                assert!(result.is_err());
                assert_eq!(pumped.unwrap_err().code, "BadDigest");
                assert_eq!(bytes, &data[..block]);
            }
            assert!(pages.iter().all(Bytes::is_unique));
        }
    }

    #[tokio::test]
    async fn direct_body_requires_matching_sha_and_verified_eof() {
        use crate::daemon::executor::write_queue::WriteBody;
        use std::io::Read;
        let data = vec![0x5a; 2 * crate::tape::commands::BATCH_RECORD_BYTES];
        let digest: [u8; 32] = Sha256::digest(&data).into();
        let sha_hex = digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let request = |sha: &str, payload: Vec<u8>| {
            axum::http::Request::builder()
                .header("content-length", data.len())
                .header("x-amz-content-sha256", sha)
                .body(Body::from(payload))
                .unwrap()
        };
        for valid in [true, false] {
            let mut payload = data.clone();
            if !valid {
                payload[0] ^= 1;
            }
            let input =
                direct_request(request(&sha_hex, payload.clone()), data.len() as u64).unwrap();
            let (body, sender) = WriteBody::stream();
            let crate::daemon::media_write::UploadSource::Direct(body) = body.media_source() else {
                panic!("direct input")
            };
            let reader = tokio::task::spawn_blocking(move || {
                let mut bytes = Vec::new();
                let result = match body.open() {
                    Ok(mut reader) => reader.read_to_end(&mut bytes),
                    Err(error) => Err(error),
                };
                assert!(body.open().is_err());
                (result, bytes)
            });
            let pumped = input.pump(sender).await;
            let (read, bytes) = reader.await.unwrap();
            if valid {
                pumped.unwrap();
                read.unwrap();
                assert_eq!(bytes, data);
            } else {
                assert_eq!(pumped.unwrap_err().status, 400);
                assert_eq!(read.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
                // The blocking reader can observe cancellation between two
                // reads of the first record. The unverified final record stays
                // withheld even when a prefix has reached the consumer.
                assert!(bytes.len() <= crate::tape::commands::BATCH_RECORD_BYTES);
                assert!(payload.starts_with(&bytes));
            }
        }
        let req = axum::http::Request::builder()
            .header("content-length", data.len())
            .header("x-amz-content-sha256", &sha_hex)
            .header("x-amz-checksum-sha256", STANDARD.encode([0u8; 32]))
            .body(Body::empty())
            .unwrap();
        assert!(direct_request(req, data.len() as u64).is_err());
        let req = axum::http::Request::builder()
            .header("content-length", data.len())
            .body(Body::from(data.clone()))
            .unwrap();
        assert!(direct_request(req, data.len() as u64).is_err());
    }

    #[test]
    fn large_put_keeps_the_bounded_direct_body_path() {
        let length = (64u64 << 30) + 524_288;
        let req = Request::builder()
            .header("content-length", length)
            .header("x-amz-content-sha256", "a5".repeat(32))
            .body(Body::empty())
            .unwrap();
        // Header admission must select the same streaming producer above the
        // original inline digest limit; receiving still verifies length/SHA.
        assert!(stream_request(req, 128u64 << 30).is_ok());
    }

    #[tokio::test]
    async fn ordinary_stream_verifies_short_tail_before_release() {
        use std::io::Read;
        let n = crate::tape::commands::BATCH_RECORD_BYTES;
        let data = vec![0x5a; n * 3 + 17];
        let sha = format!("{:x}", Sha256::digest(&data));
        let req = |payload: Vec<u8>| {
            Request::builder()
                .header("content-length", data.len())
                .header("x-amz-content-sha256", &sha)
                .body(Body::from(payload))
                .unwrap()
        };
        assert!(direct_request(req(data.clone()), u64::MAX).is_ok());
        for fault in 0..4 {
            let mut payload = data.clone();
            match fault {
                1 => payload[n * 3] ^= 1,
                2 => {
                    payload.pop();
                }
                3 => payload.push(1),
                _ => {}
            }
            let input = stream_request(req(payload), u64::MAX).unwrap();
            let (body, sender) = crate::daemon::executor::write_queue::WriteBody::stream();
            let crate::daemon::media_write::UploadSource::Direct(body) = body.media_source() else {
                panic!("stream")
            };
            let read = tokio::task::spawn_blocking(move || {
                let mut saved = Vec::new();
                let result = body.open().and_then(|mut r| r.read_to_end(&mut saved));
                (saved, result)
            });
            let pumped = input.pump(sender).await;
            let (got, result) = read.await.unwrap();
            if fault == 0 {
                pumped.unwrap();
                result.unwrap();
                assert_eq!(got, data);
            } else {
                assert!(pumped.is_err() && result.is_err());
                assert!(got.len() <= n * 3);
            }
        }
    }

    #[test]
    fn put_preflight_requires_sha256_even_with_sdk_crc32() {
        let request = Request::builder()
            .header("content-length", "9")
            .header("x-amz-checksum-crc32", "y/Q5Jg==")
            .header("x-amz-sdk-checksum-algorithm", "CRC32")
            .body(Body::empty())
            .unwrap();
        let mut request = request;
        assert_eq!(
            preflight(&mut request, u64::MAX).unwrap_err().code,
            "InvalidDigest"
        );
        request
            .headers_mut()
            .insert("x-amz-content-sha256", "UNSIGNED-PAYLOAD".parse().unwrap());
        assert_eq!(
            preflight(&mut request, u64::MAX).unwrap_err().code,
            "InvalidDigest"
        );
        request
            .headers_mut()
            .insert("x-amz-content-sha256", "bad".parse().unwrap());
        assert_eq!(
            preflight(&mut request, u64::MAX).unwrap_err().code,
            "InvalidDigest"
        );
        request
            .headers_mut()
            .insert("x-amz-content-sha256", "11".repeat(32).parse().unwrap());
        assert!(preflight(&mut request, u64::MAX).is_ok());
    }

    #[test]
    fn put_preflight_rejects_invalid_empty_sha_and_unrepresentable_length() {
        for (length, code) in [
            (0, "BadDigest"),
            (
                crate::managed_catalog::MAX_DEFERRED_UPLOAD_BYTES + 1,
                "EntityTooLarge",
            ),
        ] {
            let mut request = Request::builder()
                .header("content-length", length)
                .header("x-amz-content-sha256", "11".repeat(32))
                .body(Body::empty())
                .unwrap();
            assert_eq!(preflight(&mut request, u64::MAX).unwrap_err().code, code);
        }
    }

    #[test]
    fn unsupported_or_ambiguous_write_parameters_fail_before_spooling() {
        for (name, value) in [
            ("if-match", "\""),
            ("if-match", "W/\"tag\""),
            ("if-none-match", "tag"),
            ("range", "bytes=0-1"),
        ] {
            let request = Request::builder()
                .method("PUT")
                .header(name, value)
                .body(Body::empty())
                .unwrap();
            assert!(
                validate(&request, &BTreeMap::new()).is_err(),
                "{name}={value}"
            );
        }
        let mut request = Request::builder()
            .method("PUT")
            .body(Body::empty())
            .unwrap();
        request
            .headers_mut()
            .append("if-none-match", "*".parse().unwrap());
        request
            .headers_mut()
            .append("if-none-match", "*".parse().unwrap());
        assert!(validate(&request, &BTreeMap::new()).is_err());
        for (name, value) in [
            ("content-md5", "bad"),
            ("x-amz-content-sha256", "bad"),
            ("x-amz-checksum-sha256", "bad"),
            ("x-amz-sdk-checksum-algorithm", "CRC32"),
        ] {
            let request = Request::builder()
                .header("content-length", "3")
                .header(name, value)
                .body(Body::empty())
                .unwrap();
            assert!(UploadHeaders::parse(request.headers()).is_err(), "{name}");
        }
        assert!(UploadHeaders::parse(&HeaderMap::new()).is_err());
        let request = Request::builder()
            .header("content-length", "0")
            .header(
                "x-amz-content-sha256",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            )
            .body(Body::empty())
            .unwrap();
        assert_eq!(UploadHeaders::parse(request.headers()).unwrap().length, 0);
    }
}
