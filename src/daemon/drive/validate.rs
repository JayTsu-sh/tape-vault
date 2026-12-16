use super::*;
use crate::catalog::volume_extents::VolumeExtentCache;
use crate::daemon::executor::{
    ReadError,
    monitor::{Tracked, capture_sample},
    operation_guard::{Guard, confirmed_device_failure},
};
use crate::ltfs::volume::XATTR_POOL_UUID;
use crate::managed_catalog::{TapeMonitorError, TapeMonitorSample};
use serde_json::{Value, json};
use uuid::Uuid;

pub(super) enum ValidationProof {
    Verified(serde_json::Value, Option<TapeMonitorSample>),
    Failed(String, TapeMonitorError),
}

impl Worker {
    pub(super) async fn validate_media(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
    ) -> Result<bool> {
        let control = &self.control;
        let catalog = &control.catalog;
        let claim = active.claim;
        let Some((task, owner, head)) = catalog
            .drive_device_validation(&control.serial, control.route, &self.drive, claim)
            .await
            .map_err(super::catalog)?
        else {
            active.validation_command = None;
            active.validation_proof = None;
            return Ok(false);
        };
        let operation = task.request().operation();
        let _activity = permit.begin_device_activity(claim.round)?;
        let mount = catalog
            .maintenance_mount(&control.serial, control.route, &self.drive, claim)
            .await
            .map_err(super::catalog)?;
        let authorize = |allow_cancel: bool| {
            verify_identity(&active.device, mount)?;
            let state = futures_executor::block_on(catalog.native_device_status(&task, owner))
                .map_err(super::catalog)?;
            if state["phase"] != "loaded" || (!allow_cancel && state["cancel_requested"] == true) {
                return Err(unavailable("原校验任务许可已改变"));
            }
            reservation::verify_holder(&active.device, claim.reservation())
        };
        if active
            .validation_proof
            .as_ref()
            .is_some_and(|(id, _)| *id != operation)
        {
            active.validation_proof = None;
        }
        if let Some((_, proof)) = &active.validation_proof {
            authorize(false)?;
            match proof {
                ValidationProof::Verified(index, sample) => catalog
                    .save_device_validation(&task, owner, index, head, sample.as_ref())
                    .await
                    .map_err(super::catalog)?,
                ValidationProof::Failed(detail, error) => catalog
                    .record_failed_device_validation(&task, owner, detail, error)
                    .await
                    .map_err(super::catalog)?,
            }
            active.validation_proof = None;
            return Ok(true);
        }
        let drive = Guard::new(&active.device, || authorize(true));
        if !TapeDrive::new(&drive).test_unit_ready()? {
            let command = active
                .validation_command
                .filter(|(id, _)| *id == operation)
                .map_or_else(Uuid::new_v4, |(_, command)| command);
            active.validation_command = Some((operation, command));
            if catalog
                .issue_device_validation_load(&task, owner, command)
                .await
                .map_err(super::catalog)?
            {
                active.validation_command = None;
                let load = Guard::new(&active.device, || authorize(false));
                TapeDrive::new(&load).set_threaded_once(true)?;
            }
            return Ok(true);
        }
        active.validation_command = None;
        catalog
            .record_device_validation_ready(&task, owner)
            .await
            .map_err(super::catalog)?;
        let state = catalog
            .native_device_status(&task, owner)
            .await
            .map_err(super::catalog)?;
        if state["cancel_requested"] == true {
            return Ok(true);
        }
        let probe = Guard::new_bracketed_read(&active.device, || authorize(false));
        let tracked = Tracked::new(&probe, "validate");
        let validation = validate_index(
            &tracked,
            self.files.spool_dir(),
            control.storage,
            head.volume_uuid,
            task.pool(),
            Some(head),
        );
        probe.verify_proof()?;
        let proof = match validation {
            Ok((evidence, _)) => {
                let monitor = Guard::new_bracketed_read(&active.device, || authorize(false));
                let sample = match capture_sample(&monitor, &self.drive).and_then(|sample| {
                    monitor
                        .verify_proof()
                        .map(|()| sample)
                        .map_err(|error| ReadError::Lost(error.to_string()))
                }) {
                    Ok(sample) => Some(sample),
                    Err(error) => {
                        log::warn!(
                            "驱动器 {} 原校验任务 {operation} 的 TapeAlert 未确认：{error}",
                            self.drive
                        );
                        None
                    }
                };
                ValidationProof::Verified(evidence, sample)
            }
            Err(ReadError::Failed(detail)) => {
                let error = tracked.error().unwrap_or_else(|| TapeMonitorError {
                    operation: "validate".into(),
                    cdb: Vec::new(),
                    observed_at: crate::ltfs::label::ltfs_time_now(),
                    status: None,
                    sense_key: None,
                    asc: None,
                    ascq: None,
                    raw_sense: Vec::new(),
                    received_sense_len: 0,
                    message: detail.chars().take(500).collect(),
                });
                ValidationProof::Failed(detail, error)
            }
            Err(error) => return Err(unavailable(format!("{error:?}"))),
        };
        active.validation_proof = Some((operation, proof));
        Ok(true)
    }
}

fn failed(error: impl std::fmt::Display) -> ReadError {
    ReadError::Failed(format!("介质维护失败: {error}"))
}
fn lost(error: impl std::fmt::Display) -> ReadError {
    ReadError::Lost(format!("介质维护权限或状态不可用: {error}"))
}
fn physical(error: TapeError) -> ReadError {
    if reservation::ownership_lost(&error)
        || (matches!(&error, TapeError::ScsiCommand { .. }) && !confirmed_device_failure(&error))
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
        failed(error)
    }
}
struct Workspace(std::path::PathBuf);
impl Workspace {
    fn new(parent: &std::path::Path) -> std::result::Result<Self, ReadError> {
        use std::os::unix::fs::DirBuilderExt;
        let path = parent.join(format!("fdb-maintenance-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(failed)?;
        Ok(Self(path))
    }
}
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn labels(
    device: &dyn ScsiTransport,
) -> std::result::Result<crate::ltfs::label::LtfsLabel, ReadError> {
    let a = crate::ltfs::volume::read_label_only(device).map_err(physical)?;
    let tape = TapeDrive::new(device);
    tape.locate(1, crate::ltfs::volume::LABEL_BLOCK, true)
        .map_err(physical)?;
    let mut bytes = vec![0; 64 * 1024];
    let length = tape.read_block(&mut bytes).map_err(physical)?;
    let b = crate::ltfs::label::LtfsLabel::parse(&bytes[..length]).map_err(physical)?;
    if a.location != a.index_partition
        || b.location != b.data_partition
        || (
            a.volume_uuid,
            &a.version,
            &a.creator,
            &a.format_time,
            a.index_partition,
            a.data_partition,
            a.blocksize,
            a.compression,
        ) != (
            b.volume_uuid,
            &b.version,
            &b.creator,
            &b.format_time,
            b.index_partition,
            b.data_partition,
            b.blocksize,
            b.compression,
        )
    {
        return Err(failed("两个分区的 LTFS 标签不一致"));
    }
    Ok(a)
}
fn validate_index(
    device: &dyn ScsiTransport,
    spool: &std::path::Path,
    budget: crate::local_read_storage::ReadStorageBudget,
    volume: uuid::Uuid,
    pool: Option<uuid::Uuid>,
    expected: Option<crate::managed_catalog::ActiveIndexIdentity>,
) -> std::result::Result<(Value, bool), ReadError> {
    let label = labels(device)?;
    if label.volume_uuid != volume {
        return Err(failed("卷 UUID 与原任务不符"));
    }
    let workspace = Workspace::new(spool)?;
    let mut recovery = crate::ltfs::recovery::RecoveryBudget::default();
    recovery.max_index_bytes = recovery
        .max_index_bytes
        .min(usize::try_from(budget.index_bytes).unwrap_or(usize::MAX));
    recovery.index_scratch.directory = workspace.0.clone();
    recovery.index_scratch.max_bytes = budget.index_bytes;
    recovery.index_scratch.headroom_bytes = budget.headroom_bytes;
    let captured =
        crate::ltfs::recovery::capture_index_source(&TapeDrive::new(device), &label, &recovery)
            .map_err(physical)?;
    let head = captured.construct();
    if expected.is_some_and(|e| {
        e.volume_uuid != volume
            || e.generation != head.generation
            || e.location != head.location
            || e.sha256 != head.sha256
            || e.incremental != head.incremental
    }) {
        return Err(failed("介质索引与 FDB 已发布身份不一致；不自动导入或修复"));
    }
    let marker = captured
        .header()
        .root
        .xattrs
        .iter()
        .find(|x| x.key == XATTR_POOL_UUID)
        .map(|x| x.value.as_str());
    if marker.is_some_and(|v| pool.is_some_and(|pool| uuid::Uuid::parse_str(v).ok() != Some(pool)))
    {
        return Err(failed("介质 pool UUID 标记不符"));
    }
    let path = workspace.0.join("extents.sqlite");
    let storage = crate::local_read_storage::ReadStorageBudget {
        cache_bytes: budget.cache_bytes.min(budget.index_bytes),
        ..budget
    };
    let mut reservation =
        crate::local_read_storage::CacheBuild::new(&workspace.0, storage).map_err(physical)?;
    VolumeExtentCache::build_captured(&captured, &path, &mut reservation).map_err(physical)?;
    let identity = captured.identity().map_err(physical)?;
    let files = VolumeExtentCache::open_captured(&path, &identity)
        .map_err(physical)?
        .file_count()
        .map_err(physical)?;
    let mut has_children = false;
    captured
        .for_each_entry(|entry| {
            match entry {
                crate::ltfs::index::IndexEntry::File { .. } => has_children = true,
                crate::ltfs::index::IndexEntry::Directory { path, .. } => {
                    has_children |= !path.is_empty() && path != "/"
                }
            }
            Ok(())
        })
        .map_err(physical)?;
    let result = json!({"volume":volume.to_string(),"generation":head.generation,"index_sha256":head.sha256.iter().map(|b|format!("{b:02x}")).collect::<String>(),"files":files,"scope":"label_and_index","payload_verified":false});

    Ok((result, has_children))
}
