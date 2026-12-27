//! Parent publication and per-member upload identities share the same FDB.
use super::*;
use crate::replicated_pool::ReplicatedArchive;
use sha2::{Digest, Sha256};
use tape_rs_domain::archive::{ArchivePhase, MemberProgress, Settlement};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::managed_catalog) struct CommittedMember {
    pub pool_id: Uuid,
    pub file_id: Uuid,
    pub copy_id: Uuid,
    pub volume: Uuid,
    pub generation: u64,
    pub scan: Uuid,
    pub file_uid: u64,
    pub barcode: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReplicaObjectMetadata {
    pub headers: BTreeMap<String, String>,
    pub if_match: Option<String>,
    pub if_none_match: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Published {
    pub operation: Uuid,
    pub version: u64,
    pub size: u64,
    pub sha256: [u8; 32],
    pub members: Vec<CommittedMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<ReplicaObjectMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<i64>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Child {
    pool: Uuid,
    request: Option<ActiveFileRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    drive_volume: Option<Uuid>,
    permit: Option<u16>,
    commit: Option<CommittedMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    large_binding: Option<[u8; 32]>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Job {
    input: ReplicatedArchive,
    version: u64,
    state: ArchivePhase,
    children: Vec<Child>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    object: Option<ReplicaObjectMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modified: Option<i64>,
}

// The paged digest tree can exceed a single FDB transaction. Verify all
// immutable leaves before parent publication and recheck the precise binding
// in the final transaction, following the deferred checkpoint protocol.
#[cfg(feature = "fdb")]
async fn large_member_binding_at(
    tr: &Transaction,
    request: &ActiveFileRequest,
    file: Uuid,
    copy: Uuid,
) -> Result<Option<body_layouts::CopyLayoutBinding>> {
    let namespace = request.namespace;
    let raw = tr
        .get(&copy_key(namespace, file, copy), false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let record = decode_copy(&raw)?;
    if record.size != request.expected_size
        || record.content_digest != request.expected_digest
        || record.version != 1
        || file != request.file_id
    {
        return Err(CatalogError::Corrupt(
            "大对象副本与原成员身份、长度或摘要不同",
        ));
    }
    match record.origin {
        CopyOrigin::DeferredBody {
            request_epoch,
            operation,
            ..
        } if request_epoch == request.request_epoch && operation == request.operation_id => {}
        CopyOrigin::FileRequest { request_epoch } if request_epoch == request.request_epoch => {
            // Retain previously committed ordinary member copies.
            return Ok(None);
        }
        _ => return Err(CatalogError::Corrupt("大对象副本与原成员来源不同")),
    }
    let source = reservation::deferred_body_source_at(tr, namespace, file, copy, &record).await?;
    Ok(Some(
        body_layouts::deferred_layout_at(tr, &source, body_layouts::DeferredLayoutAction::Require)
            .await?,
    ))
}

impl Job {
    fn require_original_members(&self, original: &[ReplicatedPoolMember]) -> Result<()> {
        // Admission stores the original member order, and the status view pairs
        // each member with its original library and namespace in that order.
        if self.children.len() != original.len()
            || self.children.iter().zip(original).any(|(child, member)| {
                child.pool != member.pool_id
                    || child
                        .commit
                        .as_ref()
                        .is_some_and(|commit| commit.pool_id != child.pool)
            })
        {
            return Err(CatalogError::Corrupt("原归档成员与多副本池定义不符"));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct ReplicaUpload {
    pub serial: String,
    pub spec: ActiveUploadSpec,
    pub request: Option<ActiveFileRequest>,
    pub attempt_pending: bool,
    pub volume: Option<Uuid>,
}

impl ReplicaUpload {
    pub(crate) fn matches_volume(&self, volume: Uuid, barcode: &str) -> bool {
        self.volume.is_none_or(|original| original == volume)
            && self
                .request
                .as_ref()
                .and_then(|request| request.barcode.as_deref())
                .is_none_or(|original| original == barcode)
    }
}

fn job_key(parent: Uuid, operation: Uuid) -> Vec<u8> {
    [task_key(parent, b'w').as_slice(), operation.as_bytes()].concat()
}

fn pending_key(parent: Uuid, path: &str) -> Vec<u8> {
    [task_key(parent, b'p').as_slice(), path.as_bytes()].concat()
}

fn child_key(ns: Uuid, operation: Uuid) -> Vec<u8> {
    [task_key(ns, b'u').as_slice(), operation.as_bytes()].concat()
}

fn child_operation(parent: Uuid, operation: Uuid, pool: Uuid) -> Uuid {
    let digest = Sha256::new()
        .chain_update(b"tape-rs/replica-upload/1")
        .chain_update(parent.as_bytes())
        .chain_update(operation.as_bytes())
        .chain_update(pool.as_bytes())
        .finalize();
    Uuid::from_bytes(digest[..16].try_into().expect("sha256"))
}

pub(super) fn member_path(parent: Uuid, operation: Uuid) -> String {
    format!("/.tapers-replica-{parent}-{operation}")
}

fn spec(parent: Uuid, job: &Job, pool: Uuid) -> ActiveUploadSpec {
    ActiveUploadSpec {
        pool_id: pool,
        path: member_path(parent, job.input.operation).into_bytes(),
        operation_id: child_operation(parent, job.input.operation, pool),
        expected_version: None,
        size: job.input.size,
        digest: ContentDigest::Sha256(job.input.sha256),
    }
}

fn same_input(wanted: &ActiveUploadSpec, actual: &ActiveUploadSpec) -> bool {
    wanted.pool_id == actual.pool_id
        && wanted.operation_id == actual.operation_id
        && wanted.path == actual.path
        && wanted.size == actual.size
        && wanted.digest == actual.digest
        && wanted.expected_version == actual.expected_version
}

async fn job_at(tr: &Transaction, parent: Uuid, operation: Uuid) -> Result<Option<Job>> {
    let Some(raw) = tr.get(&job_key(parent, operation), false).await? else {
        return Ok(None);
    };
    let job: Job = decode(&raw)?;
    if job.input.operation != operation || job.version != job.input.previous.unwrap_or(0) + 1 {
        return Err(CatalogError::Corrupt("多副本归档记录身份无效"));
    }
    Ok(Some(job))
}

async fn lookup_child(
    tr: &Transaction,
    ns: Uuid,
    pool: Uuid,
    operation: Uuid,
) -> Result<Option<(Uuid, Job)>> {
    let Some(parent) = parent_at(tr, ns, pool).await? else {
        return Ok(None);
    };
    let raw = tr
        .get(&child_key(ns, operation), false)
        .await?
        .ok_or(CatalogError::Invalid("多副本成员写入须使用原归档任务"))?;
    let parent_operation = uuid_from(&raw)?;
    let job = job_at(tr, parent, parent_operation)
        .await?
        .ok_or(CatalogError::Corrupt("底层池写入缺少原归档任务"))?;
    if !job.children.iter().any(|child| child.pool == pool)
        || child_operation(parent, parent_operation, pool) != operation
    {
        return Err(CatalogError::IdempotencyMismatch);
    }
    Ok(Some((parent, job)))
}

/// A recall can name a member operation admitted in the original archive.
pub(in crate::managed_catalog) async fn authorize_recall(
    tr: &Transaction,
    ns: Uuid,
    pool: Uuid,
    operation: Uuid,
    target: Option<(Uuid, &str)>,
    require_waiting: bool,
) -> Result<bool> {
    let Some((_, job)) = lookup_child(tr, ns, pool, operation).await? else {
        return Ok(false);
    };
    let child = job
        .children
        .iter()
        .find(|child| child.pool == pool)
        .ok_or(CatalogError::Incomplete)?;
    if require_waiting && (job.state != ArchivePhase::Waiting || child.commit.is_some())
        || target.is_some_and(|(volume, barcode)| {
            child
                .drive_volume
                .is_some_and(|original| volume != original)
                || child
                    .request
                    .as_ref()
                    .and_then(|request| request.barcode.as_deref())
                    .is_some_and(|original| original != barcode)
        })
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(true)
}

pub(in crate::managed_catalog) async fn authorize_spec(
    tr: &Transaction,
    ns: Uuid,
    actual: &ActiveUploadSpec,
) -> Result<bool> {
    let Some((parent, job)) = lookup_child(tr, ns, actual.pool_id, actual.operation_id).await?
    else {
        return Ok(false);
    };
    if job.state != ArchivePhase::Waiting
        || !same_input(&spec(parent, &job, actual.pool_id), actual)
    {
        return Err(CatalogError::Invalid("多副本归档不能准备新副本"));
    }
    Ok(true)
}

pub(in crate::managed_catalog) struct ChildEpochAuthorization {
    pub is_archive: bool,
    pub original_matches: bool,
}

/// Share the exact archive lookup between epoch and request checks in the
/// same read-only guard transaction. The caller checks the request match
/// after the pool barriers, preserving their existing error precedence.
pub(in crate::managed_catalog) async fn authorize_child_epoch_with_request(
    tr: &Transaction,
    ns: Uuid,
    pool: Uuid,
    epoch: u64,
    operation: Uuid,
    original: Option<&ActiveFileRequest>,
) -> Result<ChildEpochAuthorization> {
    let Some((_, job)) = lookup_child(tr, ns, pool, operation).await? else {
        return Ok(ChildEpochAuthorization {
            is_archive: false,
            original_matches: true,
        });
    };
    let request = job
        .children
        .iter()
        .find(|child| child.pool == pool)
        .and_then(|child| child.request.as_ref())
        .filter(|request| request.request_epoch == epoch)
        .ok_or(CatalogError::IdempotencyMismatch)?;
    match job.state {
        ArchivePhase::Waiting => {}
        ArchivePhase::Cancelling
            if reservation::active_file_attempt_at(tr, request)
                .await?
                .is_some() => {}
        _ => return Err(CatalogError::Invalid("原归档任务已结束或取消")),
    }
    let exact = original.is_none_or(|original| request == original);
    Ok(ChildEpochAuthorization {
        is_archive: true,
        original_matches: exact,
    })
}

pub(in crate::managed_catalog) async fn authorize_request(
    tr: &Transaction,
    request: &ActiveFileRequest,
) -> Result<()> {
    let Some(pool) = request.pool_id else {
        return Ok(());
    };
    let Some((_, job)) = lookup_child(tr, request.namespace, pool, request.operation_id).await?
    else {
        return Ok(());
    };
    if !job
        .children
        .iter()
        .any(|child| child.request.as_ref() == Some(request))
    {
        return Err(CatalogError::IdempotencyMismatch);
    }
    if job.state == ArchivePhase::Waiting
        || job.state == ArchivePhase::Cancelling
            && reservation::active_file_attempt_at(tr, request)
                .await?
                .is_some()
    {
        Ok(())
    } else {
        Err(CatalogError::Invalid("原归档任务已结束或取消"))
    }
}

/// Exact original member identity for the deferred body admission/publication.
#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) async fn authorize_deferred_member(
    tr: &Transaction,
    intent: &ActiveFileIntent,
    published: bool,
) -> Result<bool> {
    let request = intent.request();
    let pool = request.pool_id.ok_or(CatalogError::Incomplete)?;
    let Some((_, job)) = lookup_child(tr, request.namespace, pool, request.operation_id).await?
    else {
        return Ok(false);
    };
    let child = job
        .children
        .iter()
        .find(|child| child.pool == pool && child.request.as_ref() == Some(&request))
        .ok_or(CatalogError::IdempotencyMismatch)?;
    if child.drive_volume != Some(intent.volume_id) || request.barcode.is_none() {
        return Err(CatalogError::OwnerFenced);
    }
    if !published
        && job.state != ArchivePhase::Waiting
        && !(job.state == ArchivePhase::Cancelling
            && reservation::active_file_attempt_at(tr, &request)
                .await?
                .is_some())
    {
        return Err(CatalogError::Invalid("原归档任务禁止发起延迟正文写入"));
    }
    Ok(true)
}

fn history_pin(request: &ActiveFileRequest) -> Vec<u8> {
    let mut key = requests::epoch_prefix(b'F', request.namespace, request.request_epoch);
    key.extend_from_slice(request.operation_id.as_bytes());
    key
}

/// Move the already charged quota to the ordinary reservation transaction.
pub(in crate::managed_catalog) async fn take_permit(
    tr: &Transaction,
    intent: &ActiveFileIntent,
) -> Result<Option<u16>> {
    let request = intent.request();
    let Some(pool) = request.pool_id else {
        return Ok(None);
    };
    let Some((parent, mut job)) =
        lookup_child(tr, request.namespace, pool, request.operation_id).await?
    else {
        return Ok(None);
    };
    if job.state != ArchivePhase::Waiting {
        return Err(CatalogError::Invalid("原归档任务禁止发起新写入"));
    }
    let child = job
        .children
        .iter_mut()
        .find(|child| child.request.as_ref() == Some(&request))
        .ok_or(CatalogError::IdempotencyMismatch)?;
    if child
        .drive_volume
        .is_some_and(|original| original != intent.volume_id)
    {
        return Err(CatalogError::OwnerFenced);
    }
    let permit = child
        .permit
        .take()
        .ok_or(CatalogError::Invalid("原成员上传许可已结清"))?;
    if tr.get(&history_pin(&request), false).await?.as_deref() != Some(&[][..]) {
        return Err(CatalogError::Corrupt("原成员上传历史引用缺失"));
    }
    tr.set(&job_key(parent, job.input.operation), &encode(&job)?);
    Ok(Some(permit))
}

/// Recovery has proved that the original append produced no committed S4.
/// Return the child's existing quota without ending its immutable request.
pub(in crate::managed_catalog) async fn restore_permit(
    tr: &Transaction,
    request: &ActiveFileRequest,
    permit: u16,
) -> Result<bool> {
    let Some(pool) = request.pool_id else {
        return Ok(false);
    };
    let Some((parent, mut job)) =
        lookup_child(tr, request.namespace, pool, request.operation_id).await?
    else {
        return Ok(false);
    };
    let child = job
        .children
        .iter_mut()
        .find(|child| child.request.as_ref() == Some(request))
        .ok_or(CatalogError::IdempotencyMismatch)?;
    if job.state != ArchivePhase::Waiting {
        return Ok(false);
    }
    if child.commit.is_some()
        || child.permit.is_some()
        || tr.get(&history_pin(request), false).await?.as_deref() != Some(&[][..])
    {
        return Err(CatalogError::Corrupt("原成员恢复许可或历史引用不一致"));
    }
    child.permit = Some(permit);
    tr.set(&job_key(parent, job.input.operation), &encode(&job)?);
    Ok(true)
}

pub(in crate::managed_catalog) async fn recovered_member_at(
    tr: &Transaction,
    request: &ActiveFileRequest,
) -> Result<bool> {
    let Some(pool) = request.pool_id else {
        return Ok(false);
    };
    let Some((_, job)) = lookup_child(tr, request.namespace, pool, request.operation_id).await?
    else {
        return Ok(false);
    };
    Ok(job.children.iter().any(|child| {
        child.request.as_ref() == Some(request)
            && child.commit.is_none()
            && (child.permit.is_some() || job.state == ArchivePhase::Cancelled)
    }))
}

impl ManagedCatalog {
    pub(crate) async fn admit_replica_archive(
        &self,
        parent: Uuid,
        input: &ReplicatedArchive,
        routes: &BTreeMap<String, ActiveLibraryRoute>,
    ) -> Result<Value> {
        self.admit_replica_object(parent, input, None, routes).await
    }

    pub(crate) async fn admit_replica_object(
        &self,
        parent: Uuid,
        input: &ReplicatedArchive,
        object: Option<&ReplicaObjectMetadata>,
        routes: &BTreeMap<String, ActiveLibraryRoute>,
    ) -> Result<Value> {
        pool_catalog_path(parent, input.path.as_bytes())?;
        if input.operation.is_nil()
            || input.path == "/"
            || input.previous == Some(0)
            || input.previous == Some(u64::MAX)
            || input.size > MAX_DEFERRED_UPLOAD_BYTES
            || (input.size == 0 && input.sha256 != <[u8; 32]>::from(Sha256::digest([])))
            || !crate::ltfs::xml_text_valid(&input.path)
        {
            return Err(CatalogError::Invalid("多副本归档 UUID、路径或版本无效"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        // Recover a lost response from the durable original operation
                        // before requiring local executors. No child is admitted on replay.
                        let creation = read_at(&tr, parent)
                            .await?
                            .ok_or(CatalogError::Invalid("多副本池或成员不存在"))?;
                        if !creation.published {
                            return Err(CatalogError::PoolImporting);
                        }
                        for member in &creation.input.members {
                            require_catalog_member(&tr, member, Some(routes)).await?;
                        }
                        let local = require_replica_routes(&creation.input, routes);
                        if let Some(old) = job_at(&tr, parent, input.operation).await? {
                            old.require_original_members(&creation.input.members)?;
                            if old.input != *input || old.object.as_ref() != object {
                                return Err(CatalogError::IdempotencyMismatch);
                            }
                            if !matches!(
                                old.state,
                                ArchivePhase::Cancelled | ArchivePhase::Committed
                            ) || !matches!(local, Err(CatalogError::ReplicaRouteUnavailable))
                            {
                                local?;
                            }
                            return Ok(view(parent, &creation, &old));
                        }
                        local?;
                        files::require_write_path(&tr, parent, &input.path, input.previous).await?;
                        let claim = pending_key(parent, &input.path);
                        if tr.get(&claim, false).await?.is_some() {
                            return Err(CatalogError::PoolBusy);
                        }
                        let pending =
                            read_page(&tr, &task_key(parent, b'p'), None, 32, false).await?;
                        if pending.items.len() >= 32 {
                            return Err(CatalogError::PoolBusy);
                        }
                        let mut children = Vec::with_capacity(creation.input.members.len());
                        for member in &creation.input.members {
                            require_member(&tr, parent, member).await?;
                            control::management::handoff::drive::require_admitting(
                                &tr,
                                member.namespace,
                                &member.library_serial,
                            )
                            .await?;
                            let key = child_key(
                                member.namespace,
                                child_operation(parent, input.operation, member.pool_id),
                            );
                            if tr.get(&key, false).await?.is_some() {
                                return Err(CatalogError::IdempotencyMismatch);
                            }
                            tr.set(&key, input.operation.as_bytes());
                            children.push(Child {
                                pool: member.pool_id,
                                request: None,
                                drive_volume: None,
                                permit: None,
                                commit: None,
                                large_binding: None,
                            });
                        }
                        let job = Job {
                            input: input.clone(),
                            version: input.previous.unwrap_or(0) + 1,
                            state: ArchivePhase::Waiting,
                            children,
                            object: object.cloned(),
                            modified: Some(chrono::Utc::now().timestamp()),
                        };
                        tr.set(&claim, input.operation.as_bytes());
                        tr.set(&job_key(parent, input.operation), &encode(&job)?);
                        Ok(view(parent, &creation, &job))
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn replica_upload(
        &self,
        parent: Uuid,
        operation: Uuid,
        pool: Uuid,
        routes: &BTreeMap<String, ActiveLibraryRoute>,
    ) -> Result<Option<ReplicaUpload>> {
        let tr = self.db.create_trx()?;
        let creation = require_published(&tr, parent, routes).await?;
        let job = job_at(&tr, parent, operation)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        job.require_original_members(&creation.input.members)?;
        let member = member_in(&creation, pool)?;
        let child = job
            .children
            .iter()
            .find(|child| child.pool == pool)
            .ok_or(CatalogError::Incomplete)?;
        if child.commit.is_some() || job.state != ArchivePhase::Waiting {
            return Ok(None);
        }
        let attempt_pending = if let Some(request) = &child.request {
            reservation::active_file_attempt_at(&tr, request)
                .await?
                .is_some()
        } else {
            false
        };
        Ok(Some(ReplicaUpload {
            serial: member.library_serial.clone(),
            spec: spec(parent, &job, pool),
            request: child.request.clone(),
            attempt_pending,
            volume: child.drive_volume,
        }))
    }

    /// A prepare result is immutable before any upload can reach the drive.
    pub(crate) async fn pin_replica_upload(
        &self,
        parent: Uuid,
        operation: Uuid,
        request: &ActiveFileRequest,
    ) -> Result<ActiveFileRequest> {
        self.pin_replica_upload_in(parent, operation, request, None)
            .await
    }

    pub(crate) async fn pin_drive_replica_upload(
        &self,
        parent: Uuid,
        operation: Uuid,
        intent: &ActiveFileIntent,
        route: ActiveLibraryRoute,
    ) -> Result<ActiveFileRequest> {
        self.pin_replica_upload_in(parent, operation, &intent.request(), Some((intent, route)))
            .await
    }

    async fn pin_replica_upload_in(
        &self,
        parent: Uuid,
        operation: Uuid,
        request: &ActiveFileRequest,
        drive: Option<(&ActiveFileIntent, ActiveLibraryRoute)>,
    ) -> Result<ActiveFileRequest> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        request.validate()?;
                        let pool = request.pool_id.ok_or(CatalogError::Invalid("缺少底层池"))?;
                        let (owner, mut job) =
                            lookup_child(&tr, request.namespace, pool, request.operation_id)
                                .await?
                                .ok_or(CatalogError::Incomplete)?;
                        if owner != parent
                            || job.input.operation != operation
                            || job.state != ArchivePhase::Waiting
                        {
                            return Err(CatalogError::IdempotencyMismatch);
                        }
                        let wanted = spec(parent, &job, pool);
                        if request.ltfs_path()?.as_bytes() != wanted.path
                            || request.expected_size != wanted.size
                            || request.expected_digest != wanted.digest
                            || request.expected_version.is_some()
                            || request.barcode.is_some() != drive.is_some()
                        {
                            return Err(CatalogError::IdempotencyMismatch);
                        }
                        let child = job
                            .children
                            .iter_mut()
                            .find(|child| child.pool == pool)
                            .expect("validated");
                        if let Some(original) = &child.request {
                            if let Some((intent, _)) = drive
                                && child
                                    .drive_volume
                                    .is_some_and(|volume| volume != intent.volume_id)
                            {
                                return Err(CatalogError::OwnerFenced);
                            }
                            return Ok(original.clone());
                        }
                        if let Some((intent, route)) = drive {
                            let barcode =
                                request.barcode.as_deref().ok_or(CatalogError::Incomplete)?;
                            if !volume_write_binding::is_drive_epoch(intent.owner_epoch)
                                || volume_write_binding::require_for_barcode(
                                    &tr,
                                    &request.library_serial,
                                    route,
                                    intent.owner_epoch,
                                    barcode,
                                )
                                .await?
                                    != request.namespace
                                || !ManagedCatalog::verified_assignment(
                                    &tr,
                                    &request.library_serial,
                                    barcode,
                                )
                                .await?
                                .is_some_and(|assignment| {
                                    assignment.namespace == request.namespace
                                        && assignment.pool_id == pool
                                        && assignment.volume_id == Some(intent.volume_id)
                                })
                            {
                                return Err(CatalogError::OwnerFenced);
                            }
                        }
                        let window = requests::window(&tr, request.namespace).await?;
                        if request.request_epoch != window.accepting {
                            return Err(CatalogError::Incomplete);
                        }
                        let pin = history_pin(request);
                        if tr.get(&pin, false).await?.is_some() {
                            return Err(CatalogError::IdempotencyMismatch);
                        }
                        let permit = maintenance::reserve_identity(
                            &tr,
                            request.namespace,
                            request.request_epoch,
                            request.operation_id,
                        )
                        .await?
                        .ok_or(CatalogError::PoolBusy)?;
                        child.request = Some(request.clone());
                        child.drive_volume = drive.map(|(intent, _)| intent.volume_id);
                        child.permit = Some(permit);
                        tr.set(&pin, &[]);
                        tr.set(&job_key(parent, operation), &encode(&job)?);
                        Ok(request.clone())
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn replica_archive_status(
        &self,
        parent: Uuid,
        operation: Uuid,
        cancel: bool,
        routes: &BTreeMap<String, ActiveLibraryRoute>,
    ) -> Result<Option<Value>> {
        self.replica_archive_status_in(parent, operation, cancel, routes, false)
            .await
    }

    pub(crate) async fn owner_archive_status(
        &self,
        parent: Uuid,
        operation: Uuid,
        routes: &BTreeMap<String, ActiveLibraryRoute>,
    ) -> Result<Option<Value>> {
        self.replica_archive_status_in(parent, operation, false, routes, true)
            .await
    }

    async fn replica_archive_status_in(
        &self,
        parent: Uuid,
        operation: Uuid,
        cancel: bool,
        routes: &BTreeMap<String, ActiveLibraryRoute>,
        owner_query: bool,
    ) -> Result<Option<Value>> {
        #[cfg(feature = "fdb")]
        let verified = {
            let mut verified = BTreeMap::new();
            let tr = self.db.create_trx()?;
            if let Some(job) = job_at(&tr, parent, operation).await? {
                if job.input.size > MAX_UPLOAD_DIGEST_BYTES
                    && !matches!(job.state, ArchivePhase::Cancelled | ArchivePhase::Committed)
                {
                    let creation = require_published_query(&tr, parent, Some(routes)).await?;
                    job.require_original_members(&creation.input.members)?;
                    for child in job.children {
                        let Some(request) = child.request else {
                            continue;
                        };
                        let tr = self.db.create_trx()?;
                        let identity = if let Some(commit) = child.commit {
                            Some((commit.file_id, commit.copy_id))
                        } else {
                            upload_receipts::replica_commit_at(&tr, &request)
                                .await?
                                .map(|(receipt, _)| (receipt.file_id, receipt.copy_id))
                        };
                        if let Some((file, copy)) = identity {
                            if let Some(binding) =
                                large_member_binding_at(&tr, &request, file, copy).await?
                            {
                                body_layouts::paged_digests::verify(self, &binding).await?;
                                verified.insert(copy, binding.fingerprint()?);
                            }
                        }
                    }
                }
            }
            verified
        };
        #[cfg(feature = "fdb")]
        let verified = &verified;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let creation = if owner_query {
                            // Terminal owner queries can discover registered remote
                            // members. An explicitly configured legacy route is
                            // also valid when the library has no registry row.
                            let creation = read_at(&tr, parent)
                                .await?
                                .ok_or(CatalogError::Invalid("多副本池或成员不存在"))?;
                            for member in &creation.input.members {
                                let legacy = if member.logical_library.is_none()
                                    && !logical_libraries::logical_business_enabled_at(
                                        &tr,
                                        &member.library_serial,
                                    )
                                    .await?
                                {
                                    Some(routes)
                                } else {
                                    None
                                };
                                require_catalog_member(&tr, member, legacy).await?;
                            }
                            if !creation.published {
                                return Err(CatalogError::PoolImporting);
                            }
                            creation
                        } else {
                            require_published_query(&tr, parent, Some(routes)).await?
                        };
                        let Some(mut job) = job_at(&tr, parent, operation).await? else {
                            return Ok(None);
                        };
                        job.require_original_members(&creation.input.members)?;
                        if matches!(job.state, ArchivePhase::Cancelled | ArchivePhase::Committed) {
                            return Ok(Some(view(parent, &creation, &job)));
                        }
                        // Polling a nonterminal job can publish a version or
                        // release permits. Keep the full local admission gate.
                        if owner_query {
                            require_replica_routes(&creation.input, routes)?;
                        }
                        let mut progressed = cancel && job.state.request_cancellation();
                        let mut active = false;
                        for child in &mut job.children {
                            let Some(request) = &child.request else {
                                continue;
                            };
                            if let Some(commit) = &child.commit {
                                #[cfg(feature = "fdb")]
                                if job.input.size > MAX_UPLOAD_DIGEST_BYTES {
                                    let binding = large_member_binding_at(
                                        &tr,
                                        request,
                                        commit.file_id,
                                        commit.copy_id,
                                    )
                                    .await?
                                    .map(|binding| binding.fingerprint())
                                    .transpose()?;
                                    if child.large_binding.is_some()
                                        && child.large_binding != binding
                                    {
                                        return Err(CatalogError::Corrupt(
                                            "原大对象成员布局证明已改变",
                                        ));
                                    }
                                    if let Some(binding) = binding {
                                        if verified.get(&commit.copy_id) != Some(&binding) {
                                            active = true;
                                        } else if child.large_binding.is_none() {
                                            child.large_binding = Some(binding);
                                            progressed = true;
                                        }
                                    }
                                }
                                continue;
                            }
                            if let Some((receipt, barcode)) =
                                upload_receipts::replica_commit_at(&tr, request).await?
                            {
                                #[cfg(feature = "fdb")]
                                if receipt.size > MAX_UPLOAD_DIGEST_BYTES {
                                    if let Some(binding) = large_member_binding_at(
                                        &tr,
                                        request,
                                        receipt.file_id,
                                        receipt.copy_id,
                                    )
                                    .await?
                                    {
                                        let fingerprint = binding.fingerprint()?;
                                        if verified.get(&receipt.copy_id) != Some(&fingerprint) {
                                            active = true;
                                            continue;
                                        }
                                        child.large_binding = Some(fingerprint);
                                    }
                                }
                                if child
                                    .drive_volume
                                    .is_some_and(|volume| volume != receipt.volume_id)
                                    || request
                                        .barcode
                                        .as_ref()
                                        .is_some_and(|original| original != &barcode)
                                {
                                    return Err(CatalogError::Corrupt(
                                        "副本原提交证明的卷身份已改变",
                                    ));
                                }
                                child.commit = Some(CommittedMember {
                                    pool_id: child.pool,
                                    file_id: receipt.file_id,
                                    copy_id: receipt.copy_id,
                                    volume: receipt.volume_id,
                                    generation: receipt.volume_generation,
                                    scan: receipt.volume_scan_id,
                                    file_uid: receipt.ltfs_file_uid,
                                    barcode,
                                });
                                if child.permit.is_some() {
                                    return Err(CatalogError::Corrupt(
                                        "已提交成员仍占用未使用许可",
                                    ));
                                }
                                tr.clear(&history_pin(request));
                                progressed = true;
                            } else if reservation::active_file_attempt_at(&tr, request)
                                .await?
                                .is_some()
                            {
                                active = true;
                            }
                        }
                        let claim = pending_key(parent, &job.input.path);
                        if tr.get(&claim, false).await?.as_deref() != Some(operation.as_bytes()) {
                            return Err(CatalogError::Corrupt("原归档路径占用缺失"));
                        }
                        let progress = MemberProgress {
                            required: creation.input.members.len(),
                            committed: job
                                .children
                                .iter()
                                .filter(|child| child.commit.is_some())
                                .count(),
                            unresolved_attempt: active,
                        };
                        match job.state.settlement(progress) {
                            Settlement::Cancel => {
                                for child in &mut job.children {
                                    if let Some(request) = &child.request {
                                        if let Some(permit) = child.permit.take() {
                                            maintenance::release(&tr, request.namespace, permit)
                                                .await?
                                                .apply(&tr);
                                        }
                                        tr.clear(&history_pin(request));
                                    }
                                }
                                job.state = ArchivePhase::Cancelled;
                                tr.clear(&claim);
                                progressed = true;
                            }
                            Settlement::Publish => {
                                files::publish_archive(
                                    &tr,
                                    parent,
                                    &job.input,
                                    Published {
                                        operation,
                                        version: job.version,
                                        size: job.input.size,
                                        sha256: job.input.sha256,
                                        object: job.object.clone(),
                                        modified: job.modified,
                                        members: job
                                            .children
                                            .iter()
                                            .filter_map(|child| child.commit.clone())
                                            .collect(),
                                    },
                                )
                                .await?;
                                job.state = ArchivePhase::Committed;
                                tr.clear(&claim);
                                progressed = true;
                            }
                            Settlement::Wait => {}
                        }
                        if progressed {
                            tr.set(&job_key(parent, operation), &encode(&job)?);
                        }
                        let mut view = view(parent, &creation, &job);
                        if active {
                            view["active_attempt"] = json!(true);
                        }
                        Ok(Some(view))
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}

pub(super) async fn require_published(
    tr: &Transaction,
    id: Uuid,
    routes: &BTreeMap<String, ActiveLibraryRoute>,
) -> Result<Creation> {
    require_published_query(tr, id, Some(routes)).await
}

pub(super) async fn require_published_query(
    tr: &Transaction,
    id: Uuid,
    configured: Option<&BTreeMap<String, ActiveLibraryRoute>>,
) -> Result<Creation> {
    let pool = read_at(tr, id)
        .await?
        .ok_or(CatalogError::Invalid("多副本池或成员不存在"))?;
    if let Some(routes) = configured {
        if pool
            .input
            .members
            .iter()
            .any(|m| !routes.contains_key(&m.library_serial))
        {
            for member in &pool.input.members {
                require_catalog_member(tr, member, Some(routes)).await?;
            }
        }
        require_replica_routes(&pool.input, routes)?;
    } else {
        super::require_query_members(tr, &pool.input, None).await?;
    }
    if !pool.published {
        return Err(CatalogError::PoolImporting);
    }
    Ok(pool)
}

pub(super) fn member_in(creation: &Creation, pool: Uuid) -> Result<&ReplicatedPoolMember> {
    creation
        .input
        .members
        .iter()
        .find(|member| member.pool_id == pool)
        .ok_or(CatalogError::Invalid("多副本池或成员不存在"))
}

fn view(parent: Uuid, creation: &Creation, job: &Job) -> Value {
    let members = creation.input.members.iter().zip(&job.children).map(|(member, child)| json!({
        "pool_id": child.pool, "library_serial": member.library_serial, "namespace": member.namespace,
        "prepared": child.request.is_some(), "commit": child.commit,
    })).collect::<Vec<_>>();
    json!({"id":parent,"operation":job.input.operation,"status":job.state,"path":job.input.path,
        "file_version":job.version,"size":job.input.size,"sha256":files::hex(&job.input.sha256),
        "members":members,"modified":job.modified})
}

pub(super) async fn recovery_version(
    tr: &Transaction,
    parent: Uuid,
    operation: Uuid,
) -> Result<Option<Published>> {
    let Some(job) = job_at(tr, parent, operation).await? else {
        return Ok(None);
    };
    if !matches!(job.state, ArchivePhase::Waiting | ArchivePhase::Committed) {
        return Ok(None);
    }
    Ok(Some(Published {
        operation,
        version: job.version,
        size: job.input.size,
        sha256: job.input.sha256,
        object: job.object,
        modified: job.modified,
        members: job
            .children
            .into_iter()
            .filter_map(|child| child.commit)
            .collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_archive_members_are_required_before_execution_or_publication() {
        let originals =
            [Uuid::from_u128(1), Uuid::from_u128(2)].map(|pool_id| ReplicatedPoolMember {
                library_serial: "SIM".to_owned(),
                namespace: Uuid::from_u128(3),
                logical_library: None,
                pool_id,
                name: pool_id.to_string(),
                tapes: Vec::new(),
                confirm_format: false,
            });
        let mut job = Job {
            input: ReplicatedArchive {
                operation: Uuid::from_u128(4),
                path: "/a".to_owned(),
                previous: None,
                size: 1,
                sha256: [0; 32],
            },
            version: 1,
            state: ArchivePhase::Waiting,
            children: originals
                .iter()
                .map(|member| Child {
                    pool: member.pool_id,
                    request: None,
                    drive_volume: None,
                    permit: None,
                    commit: None,
                    large_binding: None,
                })
                .collect(),
            object: None,
            modified: None,
        };
        assert!(job.require_original_members(&originals).is_ok());
        assert_eq!(serde_json::to_value(&job).unwrap()["state"], "waiting");
        job.children.swap(0, 1);
        assert!(matches!(
            job.require_original_members(&originals),
            Err(CatalogError::Corrupt(_))
        ));
        job.children.pop();
        assert!(matches!(
            job.require_original_members(&originals),
            Err(CatalogError::Corrupt(_))
        ));
    }
}

// Simulate durable member receipts or cancellation in flight. The actual
// endpoint must still settle the parent in its normal FDB transaction.
#[cfg(test)]
pub(super) async fn stage_job(
    catalog: &ManagedCatalog,
    pool: Uuid,
    operation: Uuid,
    cancelling: bool,
) {
    let tr = catalog.db.create_trx().unwrap();
    let mut job = job_at(&tr, pool, operation).await.unwrap().unwrap();
    if cancelling {
        assert!(job.state.request_cancellation());
    } else {
        for child in &mut job.children {
            child.commit = Some(CommittedMember {
                pool_id: child.pool,
                file_id: Uuid::new_v4(),
                copy_id: Uuid::new_v4(),
                volume: Uuid::new_v4(),
                generation: 1,
                scan: Uuid::new_v4(),
                file_uid: 1,
                barcode: "SIM001L8".into(),
            });
        }
    }
    tr.set(&job_key(pool, operation), &encode(&job).unwrap());
    tr.commit().await.unwrap();
}
