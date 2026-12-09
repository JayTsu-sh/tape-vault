//! S3 content writes use the same fenced FDB upload and node-mutation ledgers.
use super::*;
use crate::managed_catalog::{
    ActiveFileIntent, ActiveUploadSpec, NodeMutation, NodeMutationRequest, NodeMutationSpec,
    NodeMutationTaskKind, NodeMutationTaskState, ReadCatalogFence,
};
use http_body_util::BodyExt;
use std::sync::{Mutex, Weak};
use tokio::io::AsyncWriteExt;

use crate::daemon::drive_upload_spool::DriveSpool;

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
    check_owner(s, serial, round).await?;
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
    wait_mutation(s, serial, round, &request).await
}
async fn wait_mutation(
    s: &FdbS3,
    serial: &str,
    round: u64,
    request: &NodeMutationRequest,
) -> S3Result<()> {
    let c = request.context();
    let deadline = tokio::time::Instant::now() + s.libraries[serial].wait_timeout;
    loop {
        let status = s
            .catalog
            .node_mutation_task_status(serial, s.routes[serial], c.request_epoch, c.operation)
            .await
            .map_err(catalog_error)?
            .ok_or_else(|| unavailable("原对象修改任务缺失"))?;
        if status.task.kind != NodeMutationTaskKind::SingleNode
            || status.task.fingerprint != request.fingerprint()
        {
            return Err(unavailable("原对象修改任务身份不符"));
        }
        match status.task.state {
            NodeMutationTaskState::Completed => {
                if status.outcome.as_ref().is_none_or(|outcome| {
                    outcome.node != c.node
                        || outcome.deleted != matches!(request.mutation(), NodeMutation::Unlink)
                }) {
                    return Err(unavailable("原对象修改缺少匹配的完成回执"));
                }
                return Ok(());
            }
            NodeMutationTaskState::Rejected => return Err(conflict()),
            NodeMutationTaskState::Cancelled => {
                return Err(S3Error::new(409, "OperationAborted", "原对象修改已取消"));
            }
            _ => {}
        }
        check_owner(s, serial, round).await?;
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
struct UploadHeaders {
    length: u64,
    md5: Option<Vec<u8>>,
    sha: Option<String>,
    checksum: UploadChecksum,
    saved: BTreeMap<String, String>,
}
impl UploadHeaders {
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
            .map(str::to_owned);
        if sha
            .as_ref()
            .is_some_and(|v| v.len() != 64 || !v.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(S3Error::new(400, "InvalidDigest", "SHA-256 无效"));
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
        if saved.len() > 128 || serde_json::to_vec(&saved).expect("string map").len() > 8192 {
            return Err(S3Error::new(400, "MetadataTooLarge", "对象元数据超过预算"));
        }
        Ok(Self {
            length,
            md5,
            sha,
            checksum,
            saved,
        })
    }
}

pub(super) struct StagedUpload {
    pub file: std::fs::File,
    pub length: u64,
    pub digest: [u8; 32],
    pub md5: String,
    pub checksum: UploadChecksum,
    pub saved: BTreeMap<String, String>,
}

pub(super) async fn stage(
    context: &HttpContext,
    storage: super::super::super::fdb_read::ReadStorageBudget,
    req: Request,
) -> S3Result<StagedUpload> {
    stage_upload(context, storage, req, None).await
}

async fn stage_upload(
    context: &HttpContext,
    storage: super::super::super::fdb_read::ReadStorageBudget,
    req: Request,
    spool: Option<&DriveSpool>,
) -> S3Result<StagedUpload> {
    let mut headers = UploadHeaders::parse(req.headers())?;
    if headers.length > storage.download_bytes {
        return Err(S3Error::new(413, "EntityTooLarge", "上传超过本地暂存预算"));
    }
    let file = match spool {
        Some(spool) => {
            crate::local_read_storage::retained_upload_file(&spool.body(), headers.length, storage)
        }
        None => crate::local_read_storage::download_file(
            context.files.spool_dir(),
            headers.length,
            storage,
        ),
    }
    .map_err(|err| unavailable(format!("上传暂存不可用：{err}")))?;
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
        || headers.sha.as_ref().is_some_and(|v| {
            !v.eq_ignore_ascii_case(
                &digest
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>(),
            )
        })
        || !headers.checksum.matches(&digest, crc32.finalize())
    {
        return Err(S3Error::new(400, "BadDigest", "上传正文摘要不匹配"));
    }
    headers.checksum.save_crc32(&mut headers.saved, &digest);
    if headers.saved.len() > 128
        || serde_json::to_vec(&headers.saved)
            .expect("string map")
            .len()
            > 8192
    {
        return Err(S3Error::new(400, "MetadataTooLarge", "对象元数据超过预算"));
    }
    file.flush()
        .await
        .map_err(|err| unavailable(err.to_string()))?;
    let file = file.into_std().await;
    Ok(StagedUpload {
        file,
        length,
        digest,
        md5: format!("{md5:x}"),
        checksum: headers.checksum,
        saved: headers.saved,
    })
}

#[derive(Clone, Copy)]
pub(super) struct PutOwner<'a> {
    pub(super) context: &'a Arc<HttpContext>,
    pub(super) epoch: u64,
    pub(super) loaded: Option<(&'a DriveReadOwner, &'a str)>,
}

impl<'a> PutOwner<'a> {
    fn fence(self) -> ReadCatalogFence<'a> {
        match self.loaded {
            Some((drive, _)) if self.epoch == 0 => ReadCatalogFence::Drive(drive),
            Some((_, barcode)) => ReadCatalogFence::Writing(self.epoch, barcode),
            None => ReadCatalogFence::Library(self.epoch),
        }
    }

    pub(super) async fn activate(mut self, s: &FdbS3, serial: &str) -> S3Result<Self> {
        let Some((owner, _)) = self.loaded else {
            return Ok(self);
        };
        if let Some(epoch) = s
            .catalog
            .current_loaded_writer(serial, s.routes[serial], owner)
            .await
            .map_err(catalog_error)?
        {
            self.epoch = epoch;
            return Ok(self);
        }
        let context = self.context;
        let epoch = tokio::task::spawn_blocking({
            let context = context.clone();
            let (round, volume) = (owner.claim.round, owner.volume);
            move || {
                let (reply, received) = std::sync::mpsc::channel();
                context
                    .exec
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .send(ExecRequest::ClaimLoadedWriter {
                        round,
                        volume,
                        reply,
                    })
                    .map_err(|_| unavailable("写驱已停止"))?;
                received
                    .recv()
                    .map_err(|_| unavailable("写驱绑定回执已断开"))?
                    .map_err(|e| unavailable(e.to_string()))
            }
        })
        .await
        .map_err(|e| unavailable(e.to_string()))??;
        self.epoch = epoch;
        Ok(self)
    }

    async fn check(self, s: &FdbS3, serial: &str) -> S3Result<()> {
        let Some((drive, _)) = self.loaded else {
            return check_owner(s, serial, self.epoch).await;
        };
        if local_round(self.context) != Some(drive.claim.round) {
            return Err(unavailable("目标写驱的多数派许可已失效"));
        }
        s.catalog
            .require_loaded_writer(serial, s.routes[serial], self.epoch, drive.volume)
            .await
            .map_err(catalog_error)
    }
}

pub(super) async fn put(
    s: &FdbS3,
    serial: &str,
    pool: Uuid,
    path: &str,
    owner: PutOwner<'_>,
    req: Request,
) -> S3Result<Response> {
    let deadline = tokio::time::Instant::now() + owner.context.wait_timeout;
    let before = resolve(s, serial, pool, path).await?;
    let original = file_version(before.as_ref(), serial, pool)?;
    let route = s.routes[serial];
    conditions(req.headers(), route.route.namespace, original)?;
    let if_absent = req.headers().contains_key(header::IF_NONE_MATCH);
    let parent = path.rsplit_once('/').expect("absolute path").0;
    // Register before reading the ancestry, so another PUT publishing during
    // body intake can hand off the exact directory IDs to this request.
    let nested = if original.is_none() && !parent.is_empty() {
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
    let operation = Uuid::new_v4();
    let mut spool = if owner.loaded.is_some() {
        Some(
            DriveSpool::create(owner.context.files.spool_dir(), operation)
                .map_err(|error| unavailable(format!("写入暂存不可用：{error}")))?,
        )
    } else {
        None
    };
    let StagedUpload {
        file,
        length,
        digest,
        md5,
        checksum,
        saved,
    } = stage_upload(owner.context, s.storage, req, spool.as_ref()).await?;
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
    let library = owner.context.clone();
    let prepared = async {
        if planned_parent.is_some() && if_absent && resolve(s, serial, pool, path).await?.is_some()
        {
            return Err(precondition());
        }
        let intent: ActiveFileIntent = if let Some((_, barcode)) = owner.loaded {
            s.catalog
                .prepare_active_upload(serial, route, owner.epoch, barcode, &spec)
                .await
                .map_err(|error| match error.domain() {
                    CatalogError::Invalid(_) => conflict(),
                    _ => catalog_error(error),
                })?
        } else {
            tokio::task::spawn_blocking(move || {
                let (reply, received) = std::sync::mpsc::channel();
                library
                    .exec
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .send(ExecRequest::FdbPrepare {
                        spec: Box::new(spec),
                        barcode: None,
                        reply,
                    })
                    .map_err(|_| ReadError::Busy("设备线程已停止".into()))?;
                received
                    .recv()
                    .map_err(|_| ReadError::Busy("准备回执已断开".into()))?
            })
            .await
            .map_err(|err| unavailable(err.to_string()))?
            .map_err(|err| match err {
                ReadError::Failed(_) => conflict(),
                err => unavailable(err.to_string()),
            })?
        };
        if original.is_some_and(|(id, _)| id != intent.file_id)
            || planned_parent.is_some_and(|parent| parent != intent.parent)
        {
            return Err(conflict());
        }
        let request = intent.request();
        let metadata = FileMetadata::replacement(vec![
            Xattr {
                key: XATTR_MD5.into(),
                value: md5,
                base64: false,
            },
            Xattr {
                key: HEADERS_XATTR.into(),
                value: STANDARD.encode(serde_json::to_vec(&saved).expect("string map")),
                base64: true,
            },
        ]);
        s.catalog
            .remember_s3_upload_metadata(s.routes[serial], owner.epoch, &request, &metadata)
            .await
            .map_err(catalog_error)?;
        Ok((intent, request))
    }
    .await;
    let (intent, request) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            if created_parents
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
    let original_wire = if owner.loaded.is_some() {
        Some(crate::daemon::fdb_http::encode_upload_intent(&request).map_err(invalid)?)
    } else {
        None
    };
    let (file, mut spool) = if let Some(mut spool) = spool.take() {
        let to_save = request.clone();
        let (file, spool) = tokio::task::spawn_blocking(move || {
            spool.seal(&file, &to_save)?;
            std::io::Result::Ok((file, spool))
        })
        .await
        .map_err(|error| unavailable(error.to_string()))?
        .map_err(|error| unavailable(format!("保存原上传暂存失败：{error}")))?;
        (file, Some(spool))
    } else {
        (file, None)
    };
    let library = owner.context.clone();
    let file_id = intent.file_id;
    let loaded = owner
        .loaded
        .map(|(drive, _)| (drive.claim.round, owner.epoch));
    let result = tokio::task::spawn_blocking(move || {
        let (reply, received) = std::sync::mpsc::channel();
        library
            .exec
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(match loaded {
                Some((round, epoch)) => ExecRequest::WriteLoadedDrive {
                    round,
                    epoch,
                    intent: Box::new(request),
                    file,
                    reply,
                },
                None => ExecRequest::FdbWrite {
                    intent: Box::new(request),
                    file,
                    reply,
                },
            })
            .map_err(|_| ReadError::Busy("设备线程已停止".into()))?;
        received
            .recv()
            .map_err(|_| ReadError::Lost("写入回执已断开".into()))?
    })
    .await
    .map_err(|err| unavailable(err.to_string()))?;
    let version = match result {
        Ok(version) => {
            if let Some(spool) = spool.as_mut() {
                spool.settled();
            }
            version
        }
        Err(err) => {
            let mut outcome = if err == ReadError::Deferred {
                "等待原目标卷重新装载"
            } else {
                "结果未确认"
            };
            if created_parents && matches!(err, ReadError::Failed(_) | ReadError::Busy(_)) {
                match s
                    .catalog
                    .discard_rejected_s3_parents(route, owner.epoch, &intent)
                    .await
                {
                    Ok(true) => outcome = "写带前已拒绝",
                    Ok(false) => {}
                    Err(cleanup) => log::warn!("清理已拒绝的 S3 目录计划 {operation}：{cleanup}"),
                }
            }
            if matches!(err, ReadError::Failed(_) | ReadError::Busy(_))
                && let Some(spool) = spool.as_mut()
            {
                spool.settled();
                outcome = "写带前已拒绝";
            }
            let error = unavailable(format!(
                "原上传 {}:{}:{} {outcome}：{err}",
                intent.namespace, intent.request_epoch, intent.operation_id
            ));
            return match original_wire {
                Some(identity) => Ok(with_upload_identity(error.response(false), identity)),
                None => Err(error),
            };
        }
    };
    if let Some(((prefix, _, _), (_, dirs))) = nested.as_ref().zip(plan) {
        prefix.published(dirs);
    }
    // A loaded drive's reply already proves the original immutable FDB
    // receipt. The drive can start a recall immediately after issuing it.
    if owner.loaded.is_none() {
        owner.check(s, serial).await?;
    }
    let mut response = xml_response(200, "", true);
    response.headers_mut().insert(
        header::ETAG,
        tag(intent.namespace, file_id, version)
            .parse()
            .expect("ETag"),
    );
    if let Some((name, value)) = checksum.header() {
        response
            .headers_mut()
            .insert(name, value.parse().expect("digest"));
    }
    Ok(match original_wire {
        Some(identity) => with_upload_identity(response, identity),
        None => response,
    })
}

fn with_upload_identity(mut response: Response, encoded: String) -> Response {
    response
        .headers_mut()
        .insert("x-tapers-fdb-write", encoded.parse().expect("Base64URL"));
    response
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute(
    s: FdbS3,
    serial: String,
    pool: Uuid,
    path: String,
    round: u64,
    req: Request,
    permit: OwnedSemaphorePermit,
) -> S3Result<Response> {
    let timeout = s.libraries[&serial].wait_timeout;
    let pending = tokio::spawn(async move {
        let _permit = permit;
        if req.method() == "PUT" {
            let owner = PutOwner {
                context: &s.libraries[&serial],
                epoch: round,
                loaded: None,
            };
            return put(&s, &serial, pool, &path, owner, req).await;
        }
        let before = resolve(&s, &serial, pool, &path).await?;
        let current = file_version(before.as_ref(), &serial, pool)?;
        conditions(req.headers(), s.routes[&serial].route.namespace, current)?;
        rename::empty_body(req, timeout).await?;
        if let Some(original) = current {
            mutation(
                &s,
                &serial,
                pool,
                &path,
                round,
                NodeMutation::Unlink,
                Some(original),
            )
            .await?;
        }
        check_owner(&s, &serial, round).await?;
        Ok(xml_response(204, "", true))
    });
    match tokio::time::timeout(timeout, pending).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(unavailable(error.to_string())),
        Err(_) => Err(S3Error::new(
            504,
            "RequestTimeout",
            "原 S3 操作结果未定；核对对象及持久任务后处理",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sdk_default_crc32_headers_are_accepted() {
        let request = Request::builder()
            .header("content-length", "9")
            .header("x-amz-checksum-crc32", "y/Q5Jg==")
            .header("x-amz-sdk-checksum-algorithm", "CRC32")
            .body(Body::empty())
            .unwrap();
        assert!(UploadHeaders::parse(request.headers()).is_ok());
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
            .body(Body::empty())
            .unwrap();
        assert_eq!(UploadHeaders::parse(request.headers()).unwrap().length, 0);
    }
}
