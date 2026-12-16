//! Durable per-drive ownership and read authority. Pending fencing excludes every successor
//! until that exact attempt has a confirmed device result.

use super::*;
use crate::scsi::reservation::{PR_TYPE_EXCLUSIVE_ACCESS, PrStatus};

pub(super) mod recall;

fn confirmed_fence_predecessor(
    successor: DeviceClaim,
    interrupted: DeviceClaim,
    prior: Option<DeviceClaim>,
    observed: &PrStatus,
) -> Result<Option<DeviceClaim>> {
    if interrupted.node == successor.node {
        return Err(CatalogError::OwnerFenced);
    }
    match observed.holder {
        Some((key, PR_TYPE_EXCLUSIVE_ACCESS)) if observed.keys.as_slice() == [key] => {
            [Some(interrupted), prior]
                .into_iter()
                .flatten()
                .find(|claim| claim.node != successor.node && claim.reservation().0 == key)
                .map(Some)
                .ok_or(CatalogError::OwnerFenced)
        }
        None if prior.is_none() && observed.keys.is_empty() => Ok(None),
        _ => Err(CatalogError::OwnerFenced),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DriveReadOwner {
    pub(crate) drive: String,
    pub(crate) claim: DeviceClaim,
    pub(crate) volume: Uuid,
}

pub(crate) struct DriveStatus {
    pub(crate) owner: Option<DriveReadOwner>,
    pub(crate) idle: Option<DeviceClaim>,
    pub(crate) paused: bool,
    pub(crate) recall: Option<recall::DriveRecall>,
}

#[derive(Clone, Copy)]
pub(crate) enum ReadCatalogFence<'a> {
    Library(u64),
    Drive(&'a DriveReadOwner),
    Recalled(&'a DriveReadOwner),
    Writing(u64, &'a str),
    Reclaim(&'a ReclaimReservation, u64, Uuid, &'a str, DeviceClaim),
}

impl ReadCatalogFence<'_> {
    pub(super) async fn namespace(
        self,
        tr: &Transaction,
        serial: &str,
        route: ActiveLibraryRoute,
    ) -> Result<Uuid> {
        match self {
            Self::Library(epoch) => {
                routing::require_runtime_active_owner(tr, serial, route, epoch).await
            }
            Self::Drive(owner) => require_at(tr, serial, route, owner).await,
            Self::Recalled(owner) => recall::require_recalled_at(tr, serial, route, owner).await,
            Self::Writing(epoch, barcode) => {
                volume_write_binding::require_for_barcode(tr, serial, route, epoch, barcode).await
            }
            Self::Reclaim(parent, epoch, volume, drive, claim) => {
                let ns = routing::require_drive_ha_namespace(tr, serial, route).await?;
                if parent.serial() != serial || parent.namespace() != ns {
                    return Err(CatalogError::OwnerFenced);
                }
                control::reclaim::drive_pair::require_actor_volume_at(
                    tr, parent, epoch, drive, claim, volume,
                )
                .await?;
                control::reclaim::require_read_lane_at(tr, parent, epoch, volume).await?;
                Ok(ns)
            }
        }
    }

    pub(super) fn require_volume(self, volume: Uuid) -> Result<()> {
        if matches!(self, Self::Drive(owner) | Self::Recalled(owner) if owner.volume != volume) {
            return Err(CatalogError::OwnerFenced);
        }
        if matches!(self, Self::Reclaim(_, _, expected, _, _) if expected != volume) {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields, tag = "phase", rename_all = "snake_case")]
pub(super) enum Phase {
    Fencing {
        prior: Option<DeviceClaim>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior_volume: Option<Uuid>,
    },
    Reading {
        volume: Uuid,
    },
    Idle,
    Draining {
        volume: Uuid,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecallMount {
    pub(crate) address: u16,
    pub(crate) identity: Option<Uuid>,
    pub(crate) volume: Uuid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub(super) claim: DeviceClaim,
    pub(super) phase: Phase,
    #[serde(default, skip_serializing_if = "zero_densities")]
    pub(super) densities: u16,
    #[serde(default, skip_serializing_if = "zero_densities")]
    pub(super) write_densities: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) write_after_unix_ms: Option<u64>,
    // Keep the original physical cartridge across offer cancellation and
    // fencing, until the drive is verified empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) recall_mount: Option<RecallMount>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) identity_wait: bool,
}

impl Record {
    // Physical occupancy survives a change in execution authority.
    pub(super) fn loaded_volume(self) -> Option<Uuid> {
        match self.phase {
            Phase::Reading { volume } | Phase::Draining { volume } => Some(volume),
            Phase::Fencing { prior_volume, .. } => {
                prior_volume.or(self.recall_mount.map(|m| m.volume))
            }
            Phase::Idle => None,
        }
    }
}

fn zero_densities(value: &u16) -> bool {
    *value == 0
}

pub(super) fn owner_key(namespace: Uuid, serial: &str, drive: &str) -> Vec<u8> {
    [
        PREFIX,
        b"drive-read-owner/1/",
        namespace.as_bytes(),
        serial.as_bytes(),
        b"/",
        drive.as_bytes(),
    ]
    .concat()
}

pub(super) async fn current(tr: &Transaction, key: &[u8]) -> Result<Option<Record>> {
    tr.get(key, false)
        .await?
        .map(|bytes| {
            let record: Record = serde_json::from_slice(&bytes)
                .map_err(|_| CatalogError::Corrupt("驱动器 owner 记录格式无效"))?;
            record.claim.validate()?;
            if let Phase::Fencing { prior_volume, .. } = record.phase
                && ((record.identity_wait && prior_volume.is_none())
                    || prior_volume.is_some_and(|v| v.is_nil() || record.recall_mount.is_some_and(|m| m.volume != v)))
            {
                return Err(CatalogError::Corrupt("隔离意图的暂停卷身份不符"));
            }
            if let Phase::Fencing { prior: Some(prior), .. } = record.phase {
                prior.validate()?;
                if prior.round >= record.claim.round || prior.node == record.claim.node {
                    return Err(CatalogError::Corrupt("驱动器隔离意图的前一 owner 无效"));
                }
            }
            if matches!(record.phase, Phase::Reading { volume } | Phase::Draining { volume } if volume.is_nil()) {
                return Err(CatalogError::Corrupt("驱动器 owner 缺少装载卷身份"));
            }
            if let Some(mount) = record.recall_mount
                && (mount.volume.is_nil() || mount.identity.is_some_and(|id| id.is_nil())
                    || matches!(record.phase,Phase::Reading{volume}|Phase::Draining{volume} if volume != mount.volume))
            {
                return Err(CatalogError::Corrupt("驱动器原召回装载记录与占用卷不符"));
            }
            Ok(record)
        })
        .transpose()
}

pub(super) fn store(tr: &Transaction, key: &[u8], mut record: Record) -> Result<()> {
    if record.phase == Phase::Idle {
        record.recall_mount = None;
        record.identity_wait = false;
    }
    let bytes = serde_json::to_vec(&record)
        .map_err(|_| CatalogError::Invalid("驱动器 owner 记录无法编码"))?;
    tr.set(key, &bytes);
    Ok(())
}

#[cfg(test)]
#[test]
fn interrupted_fence_requires_an_exact_known_registration_from_a_different_node() {
    let prior = DeviceClaim { node: 1, round: 10 };
    let interrupted = DeviceClaim { node: 2, round: 20 };
    let successor = DeviceClaim { node: 3, round: 30 };
    let report = |claim: DeviceClaim| PrStatus {
        generation: 1,
        keys: vec![claim.reservation().0],
        holder: Some((claim.reservation().0, PR_TYPE_EXCLUSIVE_ACCESS)),
    };
    for observed in [prior, interrupted] {
        assert_eq!(
            confirmed_fence_predecessor(successor, interrupted, Some(prior), &report(observed))
                .unwrap(),
            Some(observed)
        );
    }
    let foreign = DeviceClaim { node: 4, round: 12 };
    let mut extra = report(interrupted);
    extra.keys.push(foreign.reservation().0);
    for observed in [report(foreign), extra] {
        assert!(
            confirmed_fence_predecessor(successor, interrupted, Some(prior), &observed).is_err()
        );
    }
    let same_node = DeviceClaim { node: 2, round: 30 };
    assert!(
        confirmed_fence_predecessor(same_node, interrupted, Some(prior), &report(interrupted))
            .is_err()
    );
    assert!(
        confirmed_fence_predecessor(same_node, interrupted, Some(prior), &report(prior)).is_err()
    );
    let empty = PrStatus {
        generation: 1,
        keys: Vec::new(),
        holder: None,
    };
    assert_eq!(
        confirmed_fence_predecessor(successor, interrupted, None, &empty).unwrap(),
        None
    );
    assert!(confirmed_fence_predecessor(successor, interrupted, Some(prior), &empty).is_err());
}

pub(super) async fn read_namespace(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
) -> Result<Uuid> {
    let ns = inflight_namespace(tr, serial, route).await?;
    control::management::moves::require_readable_at(tr, ns, serial).await?;
    Ok(ns)
}

pub(super) async fn drive_namespace(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
) -> Result<Uuid> {
    let ns = inflight_namespace(tr, serial, route).await?;
    control::management::moves::require_drive_readable_at(tr, ns, serial).await?;
    Ok(ns)
}

async fn fencing_namespace(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    drive: &str,
) -> Result<Uuid> {
    let ns = inflight_namespace(tr, serial, route).await?;
    if control::reclaim::drive_pair::reserved_volume_at(tr, ns, serial, drive)
        .await?
        .is_none()
    {
        control::management::moves::require_drive_readable_at(tr, ns, serial).await?;
    }
    Ok(ns)
}

async fn inflight_namespace(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
) -> Result<Uuid> {
    control::validate_physical_serial(serial)?;
    let ns = routing::require_expected_active_namespace(tr, serial, Some(route)).await?;
    if !control::management::handoff::drive::allow_inflight(tr, ns, serial).await? {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(ns)
}

async fn require_read_role(tr: &Transaction, ns: Uuid, drive: &str) -> Result<()> {
    let policy = control::management::extensions::settings(tr, ns, drive).await?;
    if policy["enabled"] != true
        || !policy["role"]
            .as_str()
            .is_some_and(|role| role.contains('r'))
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

pub(super) async fn require_volume(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    owner: &DriveReadOwner,
) -> Result<()> {
    require_read_role(tr, ns, &owner.drive).await?;
    let placement = control::verified_placement(tr, owner.volume)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if placement.namespace != ns || placement.library_serial != serial {
        return Err(CatalogError::Invalid("驱动器装载卷不属于当前带库"));
    }
    if control::logical_libraries::pool_resources_at(tr, ns, serial, placement.pool_id)
        .await?
        .is_some_and(|resources| !resources.drives.contains(&owner.drive))
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn require_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    owner: &DriveReadOwner,
) -> Result<Uuid> {
    let ns = drive_namespace(tr, serial, route).await?;
    let key = owner_key(ns, serial, &owner.drive);
    if !current(tr, &key).await?.is_some_and(|r| {
        r.claim == owner.claim
            && !r.identity_wait
            && r.phase
                == Phase::Reading {
                    volume: owner.volume,
                }
    }) {
        return Err(CatalogError::OwnerFenced);
    }
    require_volume(tr, ns, serial, owner).await?;
    Ok(ns)
}

impl ManagedCatalog {
    pub(crate) async fn require_drive_read_fence(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
    ) -> Result<(Option<RecallMount>, Option<Uuid>)> {
        let tr = self.db.create_trx()?;
        let ns = fencing_namespace(&tr, serial, route, drive).await?;
        require_read_role(&tr, ns, drive).await?;
        let record = current(&tr, &owner_key(ns, serial, drive))
            .await?
            .filter(|record| record.claim == claim && matches!(record.phase, Phase::Fencing { .. }))
            .ok_or(CatalogError::OwnerFenced)?;
        Ok((
            record.recall_mount,
            record
                .identity_wait
                .then(|| record.loaded_volume())
                .flatten(),
        ))
    }

    pub(crate) async fn begin_drive_read_fence(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
        observed: &PrStatus,
    ) -> Result<Option<DeviceClaim>> {
        control::validate_physical_serial(drive)?;
        claim.validate()?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = fencing_namespace(&tr, serial, route, drive).await?;
                        control::management::handoff::drive::require_unsealed(&tr, ns, serial)
                            .await?;
                        require_read_role(&tr, ns, drive).await?;
                        let key = owner_key(ns, serial, drive);
                        let previous = current(&tr, &key).await?;
                        if let Some(Record { claim: saved, phase: Phase::Fencing { prior, .. }, .. }) = previous
                            && saved == claim {
                            return Ok(prior);
                        }
                        let rejected = recall::require_drive_fence_available(&tr, ns, serial, drive).await?;
                        let prior = match previous {
                            Some(saved) if saved.claim.round >= claim.round => {
                                return Err(CatalogError::OwnerFenced);
                            }
                            Some(Record {
                                claim: interrupted,
                                phase: Phase::Fencing { prior, .. },
                                ..
                            }) => confirmed_fence_predecessor(claim, interrupted, prior, observed)?,
                            Some(Record {
                                claim: saved,
                                phase: Phase::Reading { .. } | Phase::Idle,
                                ..
                            }) => {
                                if saved.node == claim.node {
                                    return Err(CatalogError::OwnerFenced);
                                }
                                Some(saved)
                            }
                            None => None,
                            Some(record) => {
                                if record.claim.node == claim.node
                                    || !matches!(record.phase,Phase::Draining{volume} if rejected==Some((record.claim,volume)))
                                        && !control::management::moves::require_move_drive_record(
                                        &tr, ns, serial, drive, record,
                                    )
                                    .await?
                                        && !control::native_device::recoverable_unassign_record(
                                            &tr, ns, serial, route, drive, record,
                                        )
                                        .await?
                                        && !matches!(record.phase, Phase::Draining { volume } if
                                            control::tape_import::load::eviction::draining_volume_at(&tr, serial, route, drive).await? == Some(volume))
                                        && !matches!(record.phase, Phase::Draining { volume } if
                                            control::reclaim::drive_pair::reserved_volume_at(&tr, ns, serial, drive).await? == Some(volume))
                                {
                                    return Err(CatalogError::OwnerFenced);
                                }
                                Some(record.claim)
                            }
                        };
                        store(
                            &tr,
                            &key,
                            Record {
                                claim,
                                phase: Phase::Fencing { prior, prior_volume: previous.and_then(Record::loaded_volume) },
                                densities: 0,
                                write_densities: 0,
                                write_after_unix_ms: None,
                                identity_wait: previous.is_some_and(|r|r.identity_wait),
                                recall_mount: previous.and_then(|r| r.recall_mount),
                            },
                        )?;
                        Ok(prior)
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn recover_reclaim_drive(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
        densities: (u16, u16),
    ) -> Result<bool> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = inflight_namespace(&tr, serial, route).await?;
                        let Some(volume) = control::reclaim::drive_pair::reserved_volume_at(
                            &tr, ns, serial, drive,
                        )
                        .await?
                        else {
                            return Ok(false);
                        };
                        control::management::handoff::drive::require_unsealed(&tr, ns, serial)
                            .await?;
                        let key = owner_key(ns, serial, drive);
                        let original = current(&tr, &key)
                            .await?
                            .filter(|owner| owner.claim == claim)
                            .ok_or(CatalogError::OwnerFenced)?;
                        let phase = Phase::Draining { volume };
                        if original.phase == phase {
                            return Ok(true);
                        }
                        if !matches!(original.phase, Phase::Fencing { .. }) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        store(
                            &tr,
                            &key,
                            Record {
                                phase,
                                densities: densities.0,
                                write_densities: densities.1,
                                ..original
                            },
                        )?;
                        Ok(true)
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn confirm_drive_read_owner(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
        densities: (u16, u16),
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = drive_namespace(&tr, serial, route).await?;
                        require_volume(&tr, ns, serial, owner).await?;
                        let key = owner_key(ns, serial, &owner.drive);
                        let record = current(&tr, &key).await?.ok_or(CatalogError::OwnerFenced)?;
                        if record.claim != owner.claim {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let phase = Phase::Reading {
                            volume: owner.volume,
                        };
                        if record.phase == phase {
                            return Ok(());
                        }
                        if !matches!(record.phase, Phase::Fencing { .. }) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if record.identity_wait && record.loaded_volume() != Some(owner.volume) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        // Publish Reading and retire the original refusal atomically.
                        Self::clear_rejection_at(&tr, ns, serial, owner, record).await?;
                        let record = Record {
                            identity_wait: false,
                            ..record
                        };
                        store(
                            &tr,
                            &key,
                            Record {
                                phase,
                                densities: densities.0,
                                write_densities: densities.1,
                                ..record
                            },
                        )
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn current_recall_mount(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
    ) -> Result<Option<RecallMount>> {
        let tr = self.db.create_trx()?;
        let ns = drive_namespace(&tr, serial, route).await?;
        let record = current(&tr, &owner_key(ns, serial, &owner.drive))
            .await?
            .filter(|r| {
                r.claim == owner.claim
                    && r.phase
                        == Phase::Reading {
                            volume: owner.volume,
                        }
            })
            .ok_or(CatalogError::OwnerFenced)?;
        Ok(record.recall_mount)
    }

    pub(crate) async fn active_drive_read_owner(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
    ) -> Result<Option<DriveReadOwner>> {
        control::validate_physical_serial(drive)?;
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        Ok(current(&tr, &owner_key(ns, serial, drive))
            .await?
            .and_then(|record| match record.phase {
                Phase::Reading { volume } if !record.identity_wait => Some(DriveReadOwner {
                    drive: drive.into(),
                    claim: record.claim,
                    volume,
                }),
                _ => None,
            }))
    }

    // Inspection must remain possible while a mechanical gate prevents new
    // work. The owner, pause and recall come from the same read version.
    pub(crate) async fn drive_read_status(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
    ) -> Result<DriveStatus> {
        control::validate_physical_serial(drive)?;
        let tr = self.db.create_trx()?;
        let ns = inflight_namespace(&tr, serial, route).await?;
        let record = current(&tr, &owner_key(ns, serial, drive)).await?;
        let owner = record.and_then(|r| match r.phase {
            Phase::Reading { volume } | Phase::Draining { volume }
                if r.identity_wait || matches!(r.phase, Phase::Reading { .. }) =>
            {
                Some(DriveReadOwner {
                    drive: drive.into(),
                    claim: r.claim,
                    volume,
                })
            }
            _ => None,
        });
        let idle = record.filter(|r| r.phase == Phase::Idle).map(|r| r.claim);
        let paused = record.is_some_and(|r| r.identity_wait);
        let recall = recall::pending(&tr, ns, serial)
            .await?
            .filter(|r| r.phase.plan().is_some_and(|p| p.drive == drive));
        Ok(DriveStatus {
            owner,
            idle,
            paused,
            recall,
        })
    }

    pub(crate) async fn set_drive_identity_wait(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
        expected: Option<RecallMount>,
        paused: bool,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = inflight_namespace(&tr, serial, route).await?;
                        let key = owner_key(ns, serial, &owner.drive);
                        let mut record = current(&tr, &key).await?.ok_or(CatalogError::OwnerFenced)?;
                        let same_volume = matches!(record.phase,
                            Phase::Reading {volume} | Phase::Draining {volume} if volume == owner.volume
                        );
                        if record.claim != owner.claim || !same_volume || (!paused && record.recall_mount != expected) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if record.identity_wait != paused {
                            record.identity_wait = paused;
                            store(&tr, &key, record)?;
                        }
                        Ok(())
                    }.await,
                )
            })
            .await?
    }

    pub(crate) async fn require_drive_read_owner(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        require_at(&tr, serial, route, owner).await.map(|_| ())
    }
}
