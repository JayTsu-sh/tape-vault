//! Durable per-drive read authority. Pending fencing excludes every successor
//! until that exact attempt has a confirmed device result.

use super::*;
use crate::scsi::reservation::ReservationKey;

#[path = "drive_recall.rs"]
pub(super) mod recall;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(crate) struct DriveReadClaim {
    pub(crate) node: u8,
    pub(crate) round: u64,
}

impl DriveReadClaim {
    pub(crate) fn reservation(self) -> ReservationKey {
        ReservationKey::new(self.node, self.round)
    }

    fn validate(self) -> Result<()> {
        if self.node == 0 || !(1..=0xffff_ffff_ffff).contains(&self.round) {
            return Err(CatalogError::Invalid("驱动器 owner 节点或代次无效"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DriveReadOwner {
    pub(crate) drive: String,
    pub(crate) claim: DriveReadClaim,
    pub(crate) volume: Uuid,
}

#[derive(Clone, Copy)]
pub(crate) enum ReadCatalogFence<'a> {
    Library(u64),
    Drive(&'a DriveReadOwner),
    Recalled(&'a DriveReadOwner),
    Writing(u64, &'a str),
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
                drive_write_owner::require_for_barcode(tr, serial, route, epoch, barcode).await
            }
        }
    }

    pub(super) fn require_volume(self, volume: Uuid) -> Result<()> {
        if matches!(self, Self::Drive(owner) | Self::Recalled(owner) if owner.volume != volume) {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields, tag = "phase", rename_all = "snake_case")]
pub(super) enum Phase {
    Fencing { prior: Option<DriveReadClaim> },
    Reading { volume: Uuid },
    Idle,
    Draining { volume: Uuid },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub(super) claim: DriveReadClaim,
    pub(super) phase: Phase,
    #[serde(default, skip_serializing_if = "zero_densities")]
    pub(super) densities: u16,
    #[serde(default, skip_serializing_if = "zero_densities")]
    pub(super) write_densities: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) write_after_unix_ms: Option<u64>,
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
            if let Phase::Fencing { prior: Some(prior) } = record.phase {
                prior.validate()?;
                if prior.round >= record.claim.round || prior.node == record.claim.node {
                    return Err(CatalogError::Corrupt("驱动器隔离意图的前一 owner 无效"));
                }
            }
            if matches!(record.phase, Phase::Reading { volume } | Phase::Draining { volume } if volume.is_nil()) {
                return Err(CatalogError::Corrupt("驱动器 owner 缺少装载卷身份"));
            }
            Ok(record)
        })
        .transpose()
}

fn store(tr: &Transaction, key: &[u8], record: Record) -> Result<()> {
    let bytes = serde_json::to_vec(&record)
        .map_err(|_| CatalogError::Invalid("驱动器 owner 记录无法编码"))?;
    tr.set(key, &bytes);
    Ok(())
}

pub(super) async fn read_namespace(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
) -> Result<Uuid> {
    control::validate_physical_serial(serial)?;
    let ns = routing::require_expected_active_namespace(tr, serial, Some(route)).await?;
    if !control::management::handoff::drive::allow_inflight(tr, ns, serial).await? {
        return Err(CatalogError::OwnerFenced);
    }
    control::management::moves::require_readable_at(tr, ns, serial).await?;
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
    let ns = read_namespace(tr, serial, route).await?;
    let key = owner_key(ns, serial, &owner.drive);
    if !current(tr, &key).await?.is_some_and(|r| {
        r.claim == owner.claim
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
        claim: DriveReadClaim,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        require_read_role(&tr, ns, drive).await?;
        if !current(&tr, &owner_key(ns, serial, drive))
            .await?
            .is_some_and(|record| {
                record.claim == claim && matches!(record.phase, Phase::Fencing { .. })
            })
        {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(())
    }

    pub(crate) async fn begin_drive_read_fence(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DriveReadClaim,
    ) -> Result<Option<DriveReadClaim>> {
        control::validate_physical_serial(drive)?;
        claim.validate()?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = read_namespace(&tr, serial, route).await?;
                        control::management::handoff::drive::require_unsealed(&tr, ns, serial)
                            .await?;
                        require_read_role(&tr, ns, drive).await?;
                        let key = owner_key(ns, serial, drive);
                        recall::require_drive_fence_available(&tr, ns, serial, drive).await?;
                        let previous = current(&tr, &key).await?;
                        let prior = match previous {
                            Some(Record {
                                claim: saved,
                                phase: Phase::Fencing { prior },
                                ..
                            }) if saved == claim => return Ok(prior),
                            Some(saved) if saved.claim.round >= claim.round => {
                                return Err(CatalogError::OwnerFenced);
                            }
                            Some(Record {
                                phase: Phase::Fencing { .. },
                                ..
                            }) => {
                                return Err(CatalogError::OwnerFenced);
                            }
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
                            Some(Record {
                                phase: Phase::Draining { .. },
                                ..
                            }) => {
                                return Err(CatalogError::OwnerFenced);
                            }
                        };
                        store(
                            &tr,
                            &key,
                            Record {
                                claim,
                                phase: Phase::Fencing { prior },
                                densities: 0,
                                write_densities: 0,
                                write_after_unix_ms: None,
                            },
                        )?;
                        Ok(prior)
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
                        let ns = read_namespace(&tr, serial, route).await?;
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

    pub(crate) async fn active_drive_read_owner(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
    ) -> Result<Option<DriveReadOwner>> {
        control::validate_physical_serial(drive)?;
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        match current(&tr, &owner_key(ns, serial, drive)).await? {
            Some(Record {
                claim,
                phase: Phase::Reading { volume },
                ..
            }) => Ok(Some(DriveReadOwner {
                drive: drive.into(),
                claim,
                volume,
            })),
            _ => Ok(None),
        }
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
