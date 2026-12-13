//! Explicit, read-only media intake on the sole fenced device actor.
use super::*;
use crate::catalog::volume_extents::{ExpectedIndex, VolumeExtentCache};
use crate::managed_catalog::{
    CatalogError, ContentDigest, ImportSpool, StagedSourceData, TapeImport, TapeImportSource,
};
use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;

struct Workspace(PathBuf);
impl Workspace {
    fn new(parent: &std::path::Path) -> std::result::Result<Self, ReadError> {
        let path = parent.join(format!("fdb-media-intake-{}", uuid::Uuid::new_v4()));
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| ReadError::Failed(format!("创建介质接入暂存目录: {e}")))?;
        Ok(Self(path))
    }
}
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn lost(error: impl std::fmt::Display) -> ReadError {
    ReadError::Lost(format!("FDB 原生介质接入权威或状态不可用: {error}"))
}
fn physical(error: TapeError) -> ReadError {
    if ownership_lost(&error)
        || (matches!(&error, TapeError::ScsiCommand { .. })
            && !operation_guard::confirmed_device_failure(&error))
        || matches!(
            &error,
            TapeError::Io(_)
                | TapeError::Nix(_)
                | TapeError::ScsiHost(_)
                | TapeError::ScsiDriver(_)
                | TapeError::ScsiStatus { .. }
                | TapeError::InvalidResponse { .. }
                | TapeError::Busy { .. }
                | TapeError::NotReady(_)
        )
    {
        lost(error)
    } else {
        ReadError::Failed(format!("原生介质只读核验失败: {error}"))
    }
}
fn projection_error(error: CatalogError) -> ReadError {
    match error.domain() {
        CatalogError::PoolImporting => ReadError::Busy("介质任务已中止，等待回滚".into()),
        CatalogError::Invalid(reason) => ReadError::Failed((*reason).into()),
        error => lost(error),
    }
}
/// Capture and cross-check a newly formatted empty baseline using the caller's
/// original-task guarded transport. No synthetic XML or source hash is used.
pub(in crate::daemon) fn capture_empty_baseline(
    device: &dyn ScsiTransport,
    parent: &std::path::Path,
    storage: crate::local_read_storage::ReadStorageBudget,
) -> Result<TapeImportSource> {
    let workspace =
        Workspace::new(parent).map_err(|e| TapeError::Catalog(format!("空卷基线暂存: {e:?}")))?;
    let label = crate::ltfs::volume::read_label_only(device)?;
    let mut budget = crate::ltfs::recovery::RecoveryBudget::default();
    budget.index_scratch.directory = workspace.0.clone();
    budget.index_scratch.max_bytes = storage.index_bytes;
    budget.index_scratch.headroom_bytes = storage.headroom_bytes;
    let captured =
        crate::ltfs::recovery::capture_index_source(&TapeDrive::new(device), &label, &budget)?;
    let identity = captured.identity()?;
    let expected = ExpectedIndex {
        volume_uuid: identity.head().volume_uuid,
        generation: identity.head().generation,
        location: identity.head().location,
        sha256: identity.head().sha256,
    };
    let spool_path = workspace.0.join("source.sqlite");
    let cache_path = workspace.0.join("extents.sqlite");
    let cache_storage = crate::local_read_storage::ReadStorageBudget {
        cache_bytes: storage.cache_bytes.min(storage.index_bytes),
        ..storage
    };
    {
        let mut reservation =
            crate::local_read_storage::CacheBuild::new(&workspace.0, cache_storage)?;
        ImportSpool::build_captured(&captured, &spool_path, &mut reservation)?;
    }
    {
        let mut reservation =
            crate::local_read_storage::CacheBuild::new(&workspace.0, cache_storage)?;
        VolumeExtentCache::build_captured(&captured, &cache_path, &mut reservation)?;
    }
    let spool = ImportSpool::open(&spool_path, expected)?;
    let cache = VolumeExtentCache::open_captured(&cache_path, &identity)?;
    spool.verify_all()?;
    spool.verify_extent_cache(&cache)?;
    let proof = TapeImportSource {
        identity,
        files: cache.file_count()?,
        paths: spool.candidate_stats().entries,
    };
    if proof.files != 0 || proof.paths != 0 {
        return Err(TapeError::Refused {
            reason: "分配基线读回了非空索引，保留原任务核对".into(),
        });
    }
    Ok(proof)
}

fn verified_content(
    device: &dyn ScsiTransport,
    label: &crate::ltfs::label::LtfsLabel,
    cache: &VolumeExtentCache,
    entry: &crate::managed_catalog::StagedImportEntry,
) -> Result<[u8; 32]> {
    use crate::managed_catalog::{ContentDigest, StagedSourceData};
    use sha2::{Digest, Sha256};

    match entry.source_data.as_deref() {
        Some(
            [
                StagedSourceData::Data {
                    file_uid,
                    length,
                    content_digest,
                    ..
                },
            ],
        ) => {
            let file = cache.required_file_by_uid(*file_uid)?;
            if file.length != *length {
                return Err(TapeError::Catalog("副本文件长度与卷索引不符".into()));
            }
            let mut sink = ReplicaDigest {
                sha256: Sha256::new(),
                md5: matches!(content_digest, ContentDigest::Md5(_)).then(md5::Md5::new),
            };
            let actual =
                crate::ltfs::volume::read_cached_file_to_writer(device, label, &file, &mut sink)?;
            let sha256: [u8; 32] = sink.sha256.finalize().into();
            let matches_index = match content_digest {
                ContentDigest::Sha256(expected) => *expected == sha256,
                ContentDigest::Md5(expected) => sink
                    .md5
                    .is_some_and(|hash| hash.finalize().as_slice() == expected),
                ContentDigest::Unknown => true,
            };
            if actual != *length || !matches_index {
                return Err(TapeError::Catalog(
                    "副本正文校验与 LTFS 文件长度或摘要不符".into(),
                ));
            }
            Ok(sha256)
        }
        Some([StagedSourceData::NativeSymlink]) => entry
            .current_attributes
            .symlink()
            .map(|target| Sha256::digest(target.as_bytes()).into())
            .ok_or_else(|| TapeError::Catalog("副本符号链接缺少目标".into())),
        Some([StagedSourceData::NoCopy]) => Ok(Sha256::digest([]).into()),
        _ => Err(TapeError::Catalog("副本文件缺少已核验源索引".into())),
    }
}

struct ReplicaDigest {
    sha256: sha2::Sha256,
    md5: Option<md5::Md5>,
}

impl std::io::Write for ReplicaDigest {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        self.sha256.update(buffer);
        if let Some(hash) = &mut self.md5 {
            hash.update(buffer);
        }
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(in crate::daemon) async fn prepare_selected_medium(
    round: u64,
    control: &DeviceCatalog,
    intake: &TapeImport,
    device: &dyn ScsiTransport,
    can_format: impl AsyncFn() -> std::result::Result<bool, ReadError>,
) -> std::result::Result<Option<uuid::Uuid>, ReadError> {
    use crate::ltfs::volume::{FormatProbe, probe_format};
    if control
        .catalog
        .selected_intake_position(intake, round)
        .await
        .map_err(lost)?
        .is_none()
    {
        return Ok(None);
    }
    let planned = control
        .catalog
        .selected_intake_format(intake, round)
        .await
        .map_err(lost)?;
    let already_issued = planned
        .filter(|(_, issued)| *issued)
        .map(|(volume, _)| volume);
    let format_error = |error: TapeError| {
        if already_issued.is_some() && !ownership_lost(&error) {
            ReadError::Busy(format!("原初始化结果未知: {error}"))
        } else {
            physical(error)
        }
    };
    match probe_format(device).map_err(format_error)? {
        FormatProbe::Ltfs => Ok(already_issued),
        _ if already_issued.is_some() => Err(ReadError::Busy(
            "原初始化结果未知，保留原卷 UUID 和预约".into(),
        )),
        FormatProbe::Foreign(reason) => Err(ReadError::Failed(format!(
            "拒绝初始化有数据的非 LTFS 磁带: {reason}"
        ))),
        FormatProbe::Blank => {
            let Some((volume, false)) = planned else {
                return Err(ReadError::Failed(
                    "空白磁带须在原创建请求中显式确认初始化".into(),
                ));
            };
            if !can_format().await? {
                return Err(ReadError::Busy("当前磁带或驱动器未获初始化权限".into()));
            }
            if TapeDrive::new(device).write_protected().map_err(physical)? {
                return Err(ReadError::Failed("空白磁带处于写保护状态".into()));
            }
            if !assign::all_partitions_blank(device).map_err(physical)? {
                return Err(ReadError::Failed("磁带仍有非空分区，拒绝初始化".into()));
            }
            if !control
                .catalog
                .issue_selected_intake_format(intake, round, volume)
                .await
                .map_err(lost)?
            {
                return Err(ReadError::Busy("原初始化已发出，等待卷身份读回".into()));
            }
            let options = crate::ltfs::mkltfs::MkltfsOptions {
                volume_id: intake.barcode().chars().take(6).collect(),
                volume_uuid: Some(volume),
                ..Default::default()
            };
            let format = operation_guard::Guard::new(device, || {
                let allowed = futures_executor::block_on(can_format())
                    .map_err(|error| TapeError::Catalog(format!("{error:?}")))?;
                if !allowed {
                    return Err(TapeError::Catalog("原初始化权限已失效".into()));
                }
                Ok(())
            });
            match crate::ltfs::mkltfs::mkltfs(&format, &options) {
                Ok(actual) if actual == volume => Ok(Some(volume)),
                Err(error) if ownership_lost(&error) => Err(lost(error)),
                Err(error) => Err(ReadError::Busy(format!("原初始化结果未知: {error}"))),
                Ok(_) => Err(ReadError::Busy("原初始化返回了不一致的卷 UUID".into())),
            }
        }
    }
}

pub(in crate::daemon) async fn project_loaded_source(
    control: &DeviceCatalog,
    intake: &TapeImport,
    round: u64,
    device: &dyn ScsiTransport,
    spool_dir: &std::path::Path,
    formatted: Option<uuid::Uuid>,
    live: impl AsyncFn() -> std::result::Result<serde_json::Value, ReadError>,
) -> std::result::Result<TapeImportSource, ReadError> {
    let source_error = |error: TapeError| {
        if formatted.is_some() && !ownership_lost(&error) {
            ReadError::Busy(format!("原初始化未完成来源验证: {error}"))
        } else {
            physical(error)
        }
    };
    let label = crate::ltfs::volume::read_label_only(device).map_err(source_error)?;
    if formatted.is_some_and(|volume| volume != label.volume_uuid) {
        return Err(ReadError::Busy(
            "卷标签与原初始化 UUID 不符，保留预约核对".into(),
        ));
    }
    if intake
        .assigned_volume()
        .map_err(lost)?
        .is_some_and(|volume| volume != label.volume_uuid)
    {
        return Err(ReadError::Failed(
            "卷标签 UUID 与既有分配不符；拒绝刷新其他介质".into(),
        ));
    }
    if intake.request().value()["change"]["volume"]
        .as_str()
        .is_some_and(|v| v != label.volume_uuid.to_string())
    {
        return Err(ReadError::Failed("卷标签 UUID 与命令显式预期不符".into()));
    }
    let workspace = Workspace::new(spool_dir)?;
    let mut budget = crate::ltfs::recovery::RecoveryBudget::default();
    budget.max_index_bytes = budget
        .max_index_bytes
        .min(usize::try_from(control.storage.index_bytes).unwrap_or(usize::MAX));
    budget.index_scratch.directory = workspace.0.clone();
    budget.index_scratch.max_bytes = control.storage.index_bytes;
    budget.index_scratch.headroom_bytes = control.storage.headroom_bytes;
    let tape = TapeDrive::new(device);
    let captured = crate::ltfs::recovery::capture_index_source(&tape, &label, &budget)
        .map_err(source_error)?;
    let identity = captured.identity().map_err(physical)?;
    let evidence = captured.scope();
    let expected = ExpectedIndex {
        volume_uuid: identity.head().volume_uuid,
        generation: identity.head().generation,
        location: identity.head().location,
        sha256: identity.head().sha256,
    };
    let storage = crate::local_read_storage::ReadStorageBudget {
        cache_bytes: control.storage.cache_bytes.min(control.storage.index_bytes),
        ..control.storage
    };
    let spool_path = workspace.0.join("source.sqlite");
    {
        let mut reserved =
            crate::local_read_storage::CacheBuild::new(&workspace.0, storage).map_err(physical)?;
        ImportSpool::build_captured(&captured, &spool_path, &mut reserved).map_err(physical)?;
    }
    let spool = ImportSpool::open(&spool_path, expected).map_err(physical)?;
    let cache_path = workspace.0.join("extents.sqlite");
    {
        let mut reserved =
            crate::local_read_storage::CacheBuild::new(&workspace.0, storage).map_err(physical)?;
        VolumeExtentCache::build_captured(&captured, &cache_path, &mut reserved)
            .map_err(physical)?;
    }
    let cache = VolumeExtentCache::open_captured(&cache_path, &identity).map_err(physical)?;
    spool.verify_extent_cache(&cache).map_err(physical)?;
    let pool = control
        .catalog
        .tape_import_pool(intake, round)
        .await
        .map_err(lost)?;
    let root = spool
        .node_by_path("")
        .map_err(physical)?
        .ok_or_else(|| ReadError::Failed("源索引缺少根目录".into()))?;
    for attr in root.attributes.xattrs().unwrap_or(&[]) {
        if (attr.key == crate::ltfs::volume::XATTR_POOL_UUID
            && uuid::Uuid::parse_str(&attr.value).ok() != Some(intake.pool()))
            || (attr.key == crate::ltfs::volume::XATTR_POOL_NAME && attr.value != pool.name)
        {
            return Err(ReadError::Failed(
                "源介质池标记与目标池不符；不自动重写标记".into(),
            ));
        }
    }
    let proof = TapeImportSource {
        identity,
        files: cache.file_count().map_err(physical)?,
        paths: spool.candidate_stats().entries,
    };
    live().await?;
    control
        .catalog
        .bind_tape_import_source(intake, round, &proof)
        .await
        .map_err(projection_error)?;
    let state = live().await?;
    if state["phase"] == "preflight" {
        let mut after = None;
        loop {
            live().await?;
            let page = spool
                .candidate_page(after.as_deref(), 8)
                .map_err(physical)?;
            for candidate in page.candidates {
                let entry = intake
                    .entry(&spool, candidate)
                    .map_err(|e| ReadError::Failed(e.to_string()))?;
                if matches!(
                    entry.source_data.as_deref(),
                    Some([StagedSourceData::Data {
                        content_digest: ContentDigest::Unknown,
                        ..
                    }])
                ) {
                    return Err(ReadError::Failed("导入正文缺少可信摘要".into()));
                }
                control
                    .catalog
                    .preflight_tape_import_entry(intake, round, &entry)
                    .await
                    .map_err(projection_error)?;
            }
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        control
            .catalog
            .begin_tape_import_projection(intake, round)
            .await
            .map_err(projection_error)?;
    }
    let state = live().await?;
    let replicated = control
        .catalog
        .replicated_intake(intake, round)
        .await
        .map_err(lost)?;
    let mut after = state["after"].as_str().map(str::to_owned);
    loop {
        live().await?;
        let page = spool
            .candidate_page(after.as_deref(), 8)
            .map_err(physical)?;
        for candidate in page.candidates {
            live().await?;
            let entry = intake
                .entry(&spool, candidate)
                .map_err(|e| ReadError::Failed(e.to_string()))?;
            if !entry.path.current().candidate.deleted
                && (replicated
                    || matches!(
                        entry.source_data.as_deref(),
                        Some([StagedSourceData::Data { .. }])
                    ))
            {
                let digest = verified_content(device, &label, &cache, &entry).map_err(physical)?;
                if replicated {
                    control
                        .catalog
                        .record_replicated_intake(intake, round, &proof, &entry, digest)
                        .await
                        .map_err(projection_error)?;
                }
            }
            control
                .catalog
                .project_captured_tape_import_entry(
                    intake, round, &entry, &captured, &label, &proof,
                )
                .await
                .map_err(projection_error)?;
        }
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    drop(captured);
    live().await?;
    let latest_label = crate::ltfs::volume::read_label_only(device).map_err(physical)?;
    if latest_label.volume_uuid != label.volume_uuid {
        return Err(ReadError::Failed("发布前卷标签身份改变".into()));
    }
    let latest = crate::ltfs::recovery::capture_index_source(&tape, &latest_label, &budget)
        .map_err(physical)?;
    if latest.identity().map_err(physical)? != proof.identity {
        return Err(ReadError::Failed("发布前介质完整来源链改变".into()));
    }
    drop(latest);
    live().await?;
    control
        .catalog
        .finish_tape_import(intake, round, &proof)
        .await
        .map_err(projection_error)?;
    info!(
        "FDB 原生介质接入完成: 条码={} 卷={} 路径={} 来源核验={:?}",
        intake.barcode(),
        proof.index().volume_uuid,
        proof.paths,
        evidence
    );
    Ok(proof)
}
