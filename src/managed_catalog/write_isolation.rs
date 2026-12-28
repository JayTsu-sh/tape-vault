//! Persistent eligibility independent of the physical owner and its reservation.
use super::*;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WriteFault {
    Volume,
    Drive,
    Path,
    Unknown,
}

impl WriteFault {
    /// An incomplete/deferred CHECK CONDITION must not diagnose a healthy
    /// drive or medium. Explicit transport loss is scoped to the node path.
    pub(crate) fn classify(error: &TapeMonitorError, path_lost: bool) -> Option<Self> {
        if path_lost {
            return Some(Self::Path);
        }
        let condition =
            crate::scsi::sense::SenseInfo::from_bytes(&error.raw_sense).current_condition();
        let valid = error.status == Some(2)
            && error.received_sense_len == error.raw_sense.len()
            && condition.map(|(k, a, q)| (Some(k), Some(a), Some(q)))
                == Some((error.sense_key, error.asc, error.ascq));
        match (valid, error.sense_key) {
            (true, Some(3)) => Some(Self::Volume),
            (true, Some(4)) => Some(Self::Drive),
            // Explicitly understood refusal/capacity conditions retain the
            // ordinary monitor and recovery semantics.
            (true, Some(5 | 7 | 13)) => None,
            _ => Some(Self::Unknown),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WriteRestrictionScope {
    Volume(Uuid),
    Drive(String),
    Path { drive: String, node: u8 },
}

impl WriteRestrictionScope {
    fn key(&self) -> Vec<u8> {
        let mut key = [PREFIX, b"write-restriction/1/"].concat();
        match self {
            Self::Volume(volume) => {
                key.push(b'V');
                key.extend_from_slice(volume.as_bytes());
            }
            Self::Drive(drive) | Self::Path { drive, .. } => {
                key.push(if matches!(self, Self::Drive(_)) {
                    b'D'
                } else {
                    b'P'
                });
                append_component(&mut key, drive.as_bytes());
                if let Self::Path { node, .. } = self {
                    key.push(*node);
                }
            }
        }
        key
    }

    fn matches(&self, owner: &DriveReadOwner) -> bool {
        match self {
            Self::Volume(volume) => *volume == owner.volume,
            Self::Drive(drive) => *drive == owner.drive,
            Self::Path { drive, node } => *drive == owner.drive && *node == owner.claim.node,
        }
    }
}

/// Transfer counts reported by the transport for the failing command.
/// They are diagnostics, not physical write progress. Never infer missing counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WriteTransferEvidence {
    pub(crate) requested_bytes: u64,
    pub(crate) transferred_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WriteRestriction {
    scope: WriteRestrictionScope,
    event: Uuid,
    library: String,
    namespace: Uuid,
    drive: String,
    volume: Uuid,
    claim: DeviceClaim,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    writer_epoch: Option<u64>,
    // New evidence of an older writer can invalidate an in-flight review
    // without replacing the newer unresolved fault in the active view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review_revision: Option<Uuid>,
    evidence: TapeMonitorError,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transfer: Option<WriteTransferEvidence>,
    fault: WriteFault,
    resolution: Option<WriteRecoveryEvidence>,
}

/// A controlled recovery executor supplies fresh diagnostic and PR evidence
/// after settling the original command lane. This record retains the review
/// even after the resource becomes eligible again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WriteRecoveryEvidence {
    pub(crate) claim: DeviceClaim,
    pub(crate) drive: String,
    pub(crate) volume: Uuid,
    pub(crate) pr: crate::scsi::reservation::PrStatus,
    pub(crate) diagnostic: String,
    // The canonical FDB index identity and measured physical EOD must both
    // accompany a volume review. Device/path review is independently scoped.
    pub(crate) volume_tail: Option<(Vec<u8>, u64)>,
}

impl WriteRecoveryEvidence {
    fn valid_for(&self, scope: &WriteRestrictionScope) -> bool {
        use crate::scsi::reservation::PR_TYPE_EXCLUSIVE_ACCESS;
        let key = self.claim.reservation().0;
        self.claim.validate().is_ok()
            && scope.matches(&DriveReadOwner {
                drive: self.drive.clone(),
                claim: self.claim,
                volume: self.volume,
            })
            && self.pr.keys.as_slice() == [key]
            && self.pr.holder == Some((key, PR_TYPE_EXCLUSIVE_ACCESS))
            && !self.diagnostic.trim().is_empty()
            && self.diagnostic.len() <= 2048
            && (matches!(scope, WriteRestrictionScope::Volume(_)) == self.volume_tail.is_some())
    }
}

const MAX_EVENT_BYTES: usize = 16_384;
// A review-revision UUID is fixed length. Reserve enough space to add it to
// an already accepted, maximum-sized active record, including legacy rows.
const MAX_REVISED_EVENT_BYTES: usize = MAX_EVENT_BYTES + 64;
// Recovery must be writable even when the original event occupies its entire
// budget. The diagnostic is bounded by valid_for; reserve separately for its
// JSON representation (including escaped characters), PR and index evidence.
const MAX_RESOLUTION_BYTES: usize = 16_384;
const MAX_ACTIVE_BYTES: usize = MAX_REVISED_EVENT_BYTES + MAX_RESOLUTION_BYTES;

fn active_size_allowed(record: &WriteRestriction, raw_len: usize) -> bool {
    let event_limit = if record.review_revision.is_some() {
        MAX_REVISED_EVENT_BYTES
    } else {
        MAX_EVENT_BYTES
    };
    if raw_len <= event_limit {
        return true;
    }
    // Only the exact additional encoded resolution consumes its own budget.
    // The unresolved record includes the literal `null` for this field.
    record.resolution.as_ref().is_some_and(|resolution| {
        serde_json::to_vec(resolution).is_ok_and(|raw| {
            raw.len() <= MAX_RESOLUTION_BYTES
                && raw_len <= event_limit + raw.len().saturating_sub(b"null".len())
        })
    })
}

async fn read_at(
    tr: &Transaction,
    scope: &WriteRestrictionScope,
) -> Result<Option<WriteRestriction>> {
    let Some(raw) = tr.get(&scope.key(), false).await? else {
        return Ok(None);
    };
    if raw.len() > MAX_ACTIVE_BYTES {
        return Err(CatalogError::Corrupt("写入隔离记录过大"));
    }
    let record: WriteRestriction =
        serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("写入隔离记录编码损坏"))?;
    if !active_size_allowed(&record, raw.len()) {
        return Err(CatalogError::Corrupt("写入隔离记录过大"));
    }
    if record.scope != *scope
        || record.event.is_nil()
        || record.claim.validate().is_err()
        || record
            .writer_epoch
            .is_some_and(|epoch| !volume_write_binding::is_drive_epoch(epoch))
        || record
            .review_revision
            .is_some_and(|revision| revision.is_nil())
        || record.namespace.is_nil()
        || record.volume.is_nil()
        || control::validate_physical_serial(&record.library).is_err()
        || control::validate_physical_serial(&record.drive).is_err()
        || !scope.matches(&DriveReadOwner {
            drive: record.drive.clone(),
            claim: record.claim,
            volume: record.volume,
        })
        || record
            .resolution
            .as_ref()
            .is_some_and(|review| !review.valid_for(scope))
    {
        return Err(CatalogError::Corrupt("写入隔离记录身份损坏"));
    }
    Ok(Some(record))
}

fn encode_active(record: &WriteRestriction) -> Result<Vec<u8>> {
    let raw = serde_json::to_vec(record).map_err(|_| CatalogError::Invalid("写入隔离编码失败"))?;
    if !active_size_allowed(record, raw.len()) {
        return Err(CatalogError::Invalid("写入隔离记录过大"));
    }
    Ok(raw)
}

fn save(tr: &Transaction, record: &WriteRestriction) -> Result<()> {
    let raw = encode_active(record)?;
    tr.set(&record.scope.key(), &raw);
    Ok(())
}

async fn eligible_at(tr: &Transaction, scope: &WriteRestrictionScope) -> Result<bool> {
    Ok(read_at(tr, scope)
        .await?
        .is_none_or(|record| record.resolution.is_some()))
}

pub(super) async fn volume_eligible_at(tr: &Transaction, volume: Uuid) -> Result<bool> {
    eligible_at(tr, &WriteRestrictionScope::Volume(volume)).await
}

pub(super) async fn drive_eligible_at(tr: &Transaction, drive: &str, node: u8) -> Result<bool> {
    let device = WriteRestrictionScope::Drive(drive.into());
    let path = WriteRestrictionScope::Path {
        drive: drive.into(),
        node,
    };
    let (device, path) = tokio::join!(eligible_at(tr, &device), eligible_at(tr, &path));
    Ok(device? && path?)
}

pub(super) async fn require_drive_at(tr: &Transaction, owner: &DriveReadOwner) -> Result<()> {
    if !drive_eligible_at(tr, &owner.drive, owner.claim.node).await? {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

pub(super) async fn require_volume_at(tr: &Transaction, volume: Uuid) -> Result<()> {
    if !volume_eligible_at(tr, volume).await? {
        return Err(CatalogError::MediaUnavailable);
    }
    Ok(())
}

async fn require_owner_identity(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    owner: &DriveReadOwner,
) -> Result<Uuid> {
    let ns = routing::require_expected_active_namespace(tr, serial, Some(route)).await?;
    let key = drive_ownership::owner_key(ns, serial, &owner.drive);
    let record = drive_ownership::current(tr, &key)
        .await?
        .ok_or(CatalogError::OwnerFenced)?;
    if record.claim != owner.claim || record.loaded_volume() != Some(owner.volume) {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(ns)
}

pub(super) async fn volume_view_at(tr: &Transaction, volume: Uuid) -> Result<serde_json::Value> {
    let record = read_at(tr, &WriteRestrictionScope::Volume(volume)).await?;
    serde_json::to_value(record).map_err(|_| CatalogError::Corrupt("卷写入隔离状态编码失败"))
}

impl ManagedCatalog {
    /// The capability probe advertises only an eligible physical drive and
    /// node path. This is independent of the cartridge currently in the drive.
    pub(crate) async fn drive_path_write_eligible(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        node: u8,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        drive_eligible_at(&tr, drive, node).await
    }

    pub(crate) async fn active_drive_write_restrictions(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
    ) -> Result<serde_json::Value> {
        control::validate_physical_serial(drive)?;
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        let device = read_at(&tr, &WriteRestrictionScope::Drive(drive.into())).await?;
        let owner =
            drive_ownership::current(&tr, &drive_ownership::owner_key(ns, serial, drive)).await?;
        let path = match owner {
            Some(record) => {
                read_at(
                    &tr,
                    &WriteRestrictionScope::Path {
                        drive: drive.into(),
                        node: record.claim.node,
                    },
                )
                .await?
            }
            None => None,
        };
        Ok(serde_json::json!({ "device": device, "current_node_path": path }))
    }

    pub(crate) async fn record_write_isolation(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
        writer_epoch: Option<u64>,
        event: Uuid,
        fault: WriteFault,
        evidence: &TapeMonitorError,
        transfer: Option<WriteTransferEvidence>,
    ) -> Result<()> {
        if event.is_nil() {
            return Err(CatalogError::Invalid("写入故障事件为空"));
        }
        let scopes = match fault {
            WriteFault::Volume => vec![WriteRestrictionScope::Volume(owner.volume)],
            WriteFault::Drive => vec![WriteRestrictionScope::Drive(owner.drive.clone())],
            WriteFault::Path => vec![WriteRestrictionScope::Path {
                drive: owner.drive.clone(),
                node: owner.claim.node,
            }],
            WriteFault::Unknown => vec![
                WriteRestrictionScope::Volume(owner.volume),
                WriteRestrictionScope::Drive(owner.drive.clone()),
            ],
        };
        let scopes = &scopes;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = match writer_epoch {
                            Some(epoch) => {
                                // The report is evidence only. The original lane may
                                // already have been replaced; it cannot authorize I/O.
                                let ns = routing::require_expected_active_namespace(
                                    &tr,
                                    serial,
                                    Some(route),
                                )
                                .await?;
                                if !volume_write_binding::has_fault_authority_at(
                                    &tr, serial, route, owner, epoch,
                                )
                                .await?
                                {
                                    return Err(CatalogError::OwnerFenced);
                                }
                                ns
                            }
                            None => require_owner_identity(&tr, serial, route, owner).await?,
                        };
                        let mut changes = Vec::with_capacity(scopes.len());
                        for scope in scopes {
                            let record = WriteRestriction {
                                scope: scope.clone(),
                                event,
                                library: serial.into(),
                                namespace: ns,
                                drive: owner.drive.clone(),
                                volume: owner.volume,
                                claim: owner.claim,
                                writer_epoch,
                                review_revision: None,
                                evidence: evidence.clone(),
                                transfer,
                                fault,
                                resolution: None,
                            };
                            let event_key =
                                [scope.key().as_slice(), b"/event/", event.as_bytes()].concat();
                            let raw = serde_json::to_vec(&record)
                                .map_err(|_| CatalogError::Invalid("写入隔离编码失败"))?;
                            if raw.len() > MAX_EVENT_BYTES {
                                return Err(CatalogError::Invalid("写入隔离记录过大"));
                            }
                            if let Some(saved) = tr.get(&event_key, false).await? {
                                if saved.as_ref() != raw.as_slice() {
                                    return Err(CatalogError::Invalid("同一故障事件证据不一致"));
                                }
                                continue;
                            }
                            // The point read conflicts with an overlapping review.
                            let prior = read_at(&tr, scope).await?;
                            let active = if let Some(mut newer) = prior.filter(|current| {
                                current.resolution.is_none()
                                    && current.namespace == ns
                                    && current.library == serial
                                    && current
                                        .writer_epoch
                                        .zip(writer_epoch)
                                        .is_some_and(|(current, incoming)| current > incoming)
                            }) {
                                newer.review_revision = Some(event);
                                encode_active(&newer)?
                            } else {
                                raw.clone()
                            };
                            changes.push((scope.key(), active, event_key, raw));
                        }
                        // retry_result commits queued mutations on domain errors:
                        // prepare every scope and archive record before writing.
                        for (scope_key, active, event_key, event_raw) in changes {
                            tr.set(&scope_key, &active);
                            tr.set(&event_key, &event_raw);
                        }
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    #[allow(dead_code)]
    pub(crate) async fn active_write_restriction(
        &self,
        scope: &WriteRestrictionScope,
    ) -> Result<Option<WriteRestriction>> {
        read_at(&self.db.create_trx()?, scope).await
    }

    // Reentry is an explicit controlled-recovery operation. A routine monitor
    // sample, takeover, index observation or timeout cannot call it implicitly.
    #[allow(dead_code)]
    pub(crate) async fn reenter_write_resource(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
        expected: &WriteRestriction,
        evidence: &WriteRecoveryEvidence,
    ) -> Result<()> {
        if !evidence.valid_for(&expected.scope)
            || !expected.scope.matches(owner)
            || evidence.claim != owner.claim
            || evidence.drive != owner.drive
            || evidence.volume != owner.volume
        {
            return Err(CatalogError::OwnerFenced);
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = require_owner_identity(&tr, serial, route, owner).await?;
                        let mut current = read_at(&tr, &expected.scope)
                            .await?
                            .ok_or(CatalogError::OwnerFenced)?;
                        if current.event != expected.event
                            || current.claim != expected.claim
                            || current.writer_epoch != expected.writer_epoch
                            || current.review_revision != expected.review_revision
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if let Some(prior) = &current.resolution {
                            return if prior == evidence {
                                Ok(())
                            } else {
                                Err(CatalogError::OwnerFenced)
                            };
                        }
                        if let Some((index, eod)) = &evidence.volume_tail {
                            let (_, head) =
                                active_volume::observed_at(&tr, serial, owner.volume).await?;
                            let mut canonical = Vec::new();
                            active_volume::encode_index(&mut canonical, head);
                            if canonical != *index
                                || *eod <= head.location.start_block
                                || *eod > u64::from(u32::MAX)
                            {
                                return Err(CatalogError::Incomplete);
                            }
                            volume_write_binding::require_review_tail_at(&tr, ns, head, *eod)
                                .await?;
                            // A prior write group or index debt may still own the
                            // volume. A successful label/index poll does not
                            // dispose of that responsibility.
                            volume_write_binding::require_settled_eviction(
                                &tr,
                                serial,
                                owner.volume,
                                head,
                            )
                            .await?;
                        }
                        current.resolution = Some(evidence.clone());
                        save(&tr, &current)
                    }
                    .await,
                )
            })
            .await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_fault_attribution_requires_current_sense_and_distinguishes_path_loss() {
        let mut error = TapeMonitorError {
            operation: "write".into(),
            cdb: vec![10, 0, 0, 0, 0, 0],
            observed_at: crate::ltfs::label::ltfs_time_now(),
            status: Some(2),
            sense_key: Some(3),
            asc: Some(12),
            ascq: Some(0),
            raw_sense: vec![0x72, 3, 12, 0, 0, 0, 0, 0],
            received_sense_len: 8,
            message: "fixture".into(),
        };
        assert_eq!(
            WriteFault::classify(&error, false),
            Some(WriteFault::Volume)
        );
        error.sense_key = Some(4);
        error.raw_sense[1] = 4;
        assert_eq!(WriteFault::classify(&error, false), Some(WriteFault::Drive));
        error.raw_sense[0] = 0x73;
        assert_eq!(
            WriteFault::classify(&error, false),
            Some(WriteFault::Unknown)
        );
        assert_eq!(WriteFault::classify(&error, true), Some(WriteFault::Path));
        error.raw_sense[0] = 0x72;
        error.raw_sense[1] = 7;
        error.sense_key = Some(7);
        assert_eq!(WriteFault::classify(&error, false), None);
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；不访问设备"]
    async fn write_isolation_preserves_other_paths_and_new_faults() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let c = ManagedCatalog::open(Some(&cluster)).unwrap();
        let ns = Uuid::new_v4();
        let serial = format!("LIB-{ns}");
        let drive = format!("DRV-{ns}");
        let other = format!("ALT-{ns}");
        let route = c
            .onboard_test_library_with_drives(&serial, ns, &[&drive, &other])
            .await
            .unwrap();
        let volume = Uuid::new_v4();
        let claim = DeviceClaim { node: 1, round: 10 };
        let owner = DriveReadOwner {
            drive: drive.clone(),
            claim,
            volume,
        };
        let path = WriteRestrictionScope::Path {
            drive: drive.clone(),
            node: 1,
        };
        let device = WriteRestrictionScope::Drive(drive.clone());
        let medium = WriteRestrictionScope::Volume(volume);
        let tr = c.db.create_trx().unwrap();
        drive_ownership::store(
            &tr,
            &drive_ownership::owner_key(ns, &serial, &drive),
            drive_ownership::Record {
                claim,
                phase: drive_ownership::Phase::Reading { volume },
                densities: 1,
                write_densities: 1,
                write_after_unix_ms: None,
                recall_mount: None,
                identity_wait: false,
            },
        )
        .unwrap();
        tr.commit().await.unwrap();
        let error = TapeMonitorError {
            operation: "write".into(),
            cdb: vec![10, 0, 0, 0, 0, 0],
            observed_at: crate::ltfs::label::ltfs_time_now(),
            status: None,
            sense_key: None,
            asc: None,
            ascq: None,
            raw_sense: vec![],
            received_sense_len: 0,
            message: "transport disconnected".into(),
        };
        // Both Unknown restriction scopes must be prepared before changing
        // either, including archive entries.
        let event_key = |scope: &WriteRestrictionScope, event: Uuid| {
            [scope.key().as_slice(), b"/event/", event.as_bytes()].concat()
        };
        let corrupt_event = Uuid::new_v4();
        let tr = c.db.create_trx().unwrap();
        tr.set(&device.key(), b"corrupt device restriction");
        tr.commit().await.unwrap();
        assert!(
            c.record_write_isolation(
                &serial,
                route,
                &owner,
                None,
                corrupt_event,
                WriteFault::Unknown,
                &error,
                None
            )
            .await
            .is_err()
        );
        let tr = c.db.create_trx().unwrap();
        assert!(tr.get(&medium.key(), false).await.unwrap().is_none());
        assert!(
            tr.get(&event_key(&medium, corrupt_event), false)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            tr.get(&event_key(&device, corrupt_event), false)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            tr.get(&device.key(), false)
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"corrupt device restriction"
        );
        tr.clear(&device.key());
        tr.commit().await.unwrap();

        let conflict = Uuid::new_v4();
        let tr = c.db.create_trx().unwrap();
        tr.set(&event_key(&device, conflict), b"conflicting second event");
        tr.commit().await.unwrap();
        assert!(
            c.record_write_isolation(
                &serial,
                route,
                &owner,
                None,
                conflict,
                WriteFault::Unknown,
                &error,
                None
            )
            .await
            .is_err()
        );
        let tr = c.db.create_trx().unwrap();
        assert!(tr.get(&medium.key(), false).await.unwrap().is_none());
        assert!(tr.get(&device.key(), false).await.unwrap().is_none());
        assert!(
            tr.get(&event_key(&medium, conflict), false)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            tr.get(&event_key(&device, conflict), false)
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"conflicting second event"
        );
        tr.clear(&event_key(&device, conflict));
        tr.commit().await.unwrap();
        let event = Uuid::new_v4();
        let mut evidence = error.clone();
        let record = WriteRestriction {
            scope: medium.clone(),
            event,
            library: serial.clone(),
            namespace: ns,
            drive: drive.clone(),
            volume,
            claim,
            writer_epoch: None,
            review_revision: None,
            evidence: evidence.clone(),
            transfer: None,
            fault: WriteFault::Unknown,
            resolution: None,
        };
        let medium_size = serde_json::to_vec(&record).unwrap().len();
        evidence.message.push_str(&"x".repeat(16_384 - medium_size));
        let mut record = WriteRestriction {
            evidence: evidence.clone(),
            ..record
        };
        assert_eq!(serde_json::to_vec(&record).unwrap().len(), 16_384);
        record.scope = device.clone();
        assert!(serde_json::to_vec(&record).unwrap().len() > 16_384);
        assert!(
            c.record_write_isolation(
                &serial,
                route,
                &owner,
                None,
                event,
                WriteFault::Unknown,
                &evidence,
                None
            )
            .await
            .is_err()
        );
        let tr = c.db.create_trx().unwrap();
        for scope in [&medium, &device] {
            assert!(tr.get(&scope.key(), false).await.unwrap().is_none());
            assert!(
                tr.get(&event_key(scope, event), false)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        c.record_write_isolation(
            &serial,
            route,
            &owner,
            None,
            Uuid::new_v4(),
            WriteFault::Path,
            &error,
            None,
        )
        .await
        .unwrap();
        let tr = c.db.create_trx().unwrap();
        assert!(!drive_eligible_at(&tr, &drive, 1).await.unwrap());
        assert!(
            c.active_drive_read_owner(&serial, route, &drive)
                .await
                .unwrap()
                .is_none()
        );
        assert!(drive_eligible_at(&tr, &drive, 2).await.unwrap());
        assert!(
            !c.drive_path_write_eligible(&serial, route, &drive, 1)
                .await
                .unwrap()
        );
        assert!(
            c.drive_path_write_eligible(&serial, route, &drive, 2)
                .await
                .unwrap()
        );
        assert!(volume_eligible_at(&tr, volume).await.unwrap());
        let original = c.drive_read_status(&serial, route, &drive).await.unwrap();
        assert_eq!(original.owner.as_ref(), Some(&owner));
        // The business lookup hides the path, while the recorded physical
        // occupant and original claim remain available for reconciliation.
        let candidate = c.db.create_trx().unwrap();
        require_volume_at(&candidate, volume).await.unwrap();
        candidate.set(
            &[PREFIX, b"test-write-candidate/", volume.as_bytes()].concat(),
            b"candidate",
        );
        let older_event = Uuid::new_v4();
        let compound_transfer = Some(WriteTransferEvidence {
            requested_bytes: 512 * 1024,
            transferred_bytes: 100 * 1024,
        });
        c.record_write_isolation(
            &serial,
            route,
            &owner,
            None,
            older_event,
            WriteFault::Unknown,
            &error,
            compound_transfer,
        )
        .await
        .unwrap();
        // An isolation committed after the candidate read invalidates the
        // older reservation transaction; no stale snapshot may win admission.
        assert!(candidate.commit().await.is_err());
        let tr = c.db.create_trx().unwrap();
        let before = read_at(&tr, &device).await.unwrap().unwrap();
        assert_eq!(before.transfer, compound_transfer);
        assert_eq!(
            read_at(&tr, &medium).await.unwrap().unwrap().transfer,
            compound_transfer
        );
        let recovery = WriteRecoveryEvidence {
            claim,
            drive: drive.clone(),
            volume,
            diagnostic: "诊断与原命令已核实".into(),
            volume_tail: None,
            pr: crate::scsi::reservation::PrStatus {
                generation: 12,
                keys: vec![claim.reservation().0],
                holder: Some((
                    claim.reservation().0,
                    crate::scsi::reservation::PR_TYPE_EXCLUSIVE_ACCESS,
                )),
            },
        };
        assert!(!drive_eligible_at(&tr, &drive, 2).await.unwrap());
        assert!(!volume_eligible_at(&tr, volume).await.unwrap());
        assert!(drive_eligible_at(&tr, &other, 1).await.unwrap());
        assert!(volume_eligible_at(&tr, Uuid::new_v4()).await.unwrap());
        assert!(read_at(&tr, &path).await.unwrap().is_some());
        assert!(read_at(&tr, &medium).await.unwrap().is_some());
        c.record_write_isolation(
            &serial,
            route,
            &owner,
            None,
            Uuid::new_v4(),
            WriteFault::Drive,
            &error,
            None,
        )
        .await
        .unwrap();
        assert!(
            c.reenter_write_resource(&serial, route, &owner, &before, &recovery)
                .await
                .is_err()
        );
        let tr = c.db.create_trx().unwrap();
        let current = read_at(&tr, &device).await.unwrap().unwrap();
        c.reenter_write_resource(&serial, route, &owner, &current, &recovery)
            .await
            .unwrap();
        let tr = c.db.create_trx().unwrap();
        assert!(drive_eligible_at(&tr, &drive, 2).await.unwrap());
        assert!(!drive_eligible_at(&tr, &drive, 1).await.unwrap());
        assert!(!volume_eligible_at(&tr, volume).await.unwrap());
        // A lost response for the earlier event does not replace a newer review.
        c.record_write_isolation(
            &serial,
            route,
            &owner,
            None,
            older_event,
            WriteFault::Unknown,
            &error,
            compound_transfer,
        )
        .await
        .unwrap();
        let tr = c.db.create_trx().unwrap();
        assert!(drive_eligible_at(&tr, &drive, 2).await.unwrap());
        assert!(!volume_eligible_at(&tr, volume).await.unwrap());
        // A fresh fault racing an explicit review must always leave the
        // device restricted, whether recovery or the report commits first.
        c.record_write_isolation(
            &serial,
            route,
            &owner,
            None,
            Uuid::new_v4(),
            WriteFault::Drive,
            &error,
            None,
        )
        .await
        .unwrap();
        let reviewed = c.active_write_restriction(&device).await.unwrap().unwrap();
        let fresh_event = Uuid::new_v4();
        let (_, reported) = tokio::join!(
            c.reenter_write_resource(&serial, route, &owner, &reviewed, &recovery),
            c.record_write_isolation(
                &serial,
                route,
                &owner,
                None,
                fresh_event,
                WriteFault::Drive,
                &error,
                None,
            ),
        );
        reported.unwrap();
        let restricted = c.active_write_restriction(&device).await.unwrap().unwrap();
        assert_eq!(restricted.event, fresh_event);
        assert!(restricted.resolution.is_none());
        assert!(
            !c.drive_path_write_eligible(&serial, route, &drive, 2)
                .await
                .unwrap()
        );
        assert_eq!(
            c.drive_read_status(&serial, route, &drive)
                .await
                .unwrap()
                .owner,
            Some(owner.clone())
        );

        // Reopen the catalog and model an independently observed, externally
        // moved cartridge. The restriction follows the volume to a healthy
        // physical drive, while the original device remains disabled.
        let reopened = ManagedCatalog::open(Some(&cluster)).unwrap();
        let moved = DriveReadOwner {
            drive: other.clone(),
            claim: DeviceClaim { node: 2, round: 11 },
            volume,
        };
        let tr = reopened.db.create_trx().unwrap();
        for (drive, claim, phase) in [
            (&owner.drive, owner.claim, drive_ownership::Phase::Idle),
            (
                &other,
                moved.claim,
                drive_ownership::Phase::Reading { volume },
            ),
        ] {
            drive_ownership::store(
                &tr,
                &drive_ownership::owner_key(ns, &serial, drive),
                drive_ownership::Record {
                    claim,
                    phase,
                    densities: 1,
                    write_densities: 1,
                    write_after_unix_ms: None,
                    recall_mount: None,
                    identity_wait: false,
                },
            )
            .unwrap();
        }
        tr.commit().await.unwrap();
        assert!(
            reopened
                .drive_path_write_eligible(&serial, route, &other, 2)
                .await
                .unwrap()
        );
        assert!(
            !reopened
                .drive_path_write_eligible(&serial, route, &drive, 2)
                .await
                .unwrap()
        );
        assert!(
            reopened
                .active_drive_read_owner(&serial, route, &other)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            reopened
                .drive_read_status(&serial, route, &other)
                .await
                .unwrap()
                .owner,
            Some(moved)
        );
    }
}
