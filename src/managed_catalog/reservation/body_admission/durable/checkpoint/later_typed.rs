//! Resolve an original later typed group before any common index checkpoint.
//! Earlier published objects remain visible and their original claims remain
//! protected while the later group is physically unconfirmed.
use super::debt::later_recovery::LaterRecoveryPrefix;
use super::*;
use crate::error::{Result as TapeResult, TapeError};
use crate::scsi::transport::ScsiTransport;

fn catalog(error: CatalogError) -> TapeError {
    TapeError::Catalog(error.to_string())
}

fn restricted() -> TapeError {
    TapeError::RecoveryRestricted {
        reason: "后继分页正文原证明未完整，保留全卷原预约".into(),
    }
}

/// Recover the exact latest registered-but-unpublished original. A previous
/// body's marker authenticates publication, not the current physical tail.
async fn registered_at(
    tr: &Transaction,
    prefix: &LaterRecoveryPrefix,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: ReservationKey,
) -> Result<(checkpoint_common::Members, u64)> {
    prefix.require_current_at(tr).await?;
    let leader = &prefix.leader;
    let members = debt::load_ordered_group(tr, leader)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    debt::frontier::paged::require_registered_at(tr, &member_refs(&members)).await?;
    debt::directory_overlay::require_pending_typed_at(
        tr,
        leader,
        &members,
        route,
        epoch,
        reservation,
    )
    .await?;
    let expected_files = typed_checkpoint::authority_at(tr, &members, route, epoch, reservation)
        .await?
        .checked_add(prefix.proof.files)
        .ok_or(CatalogError::Corrupt("后继分页正文全卷文件数溢出"))?;
    Ok((members, expected_files))
}

impl ManagedCatalog {
    pub(super) async fn recover_later_typed_original(
        &self,
        first: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn ScsiTransport,
    ) -> TapeResult<()> {
        let (prefix, guarded) = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            let Some(prefix) = LaterRecoveryPrefix::capture_at(&tr, first)
                .await
                .map_err(catalog)?
            else {
                return Ok(());
            };
            let leader = &prefix.leader;
            let guarded = debt::paged_registration::has_guard_at(&tr, leader)
                .await
                .map_err(catalog)?;
            if !guarded
                && debt::load_ordered_group(&tr, leader)
                    .await
                    .map_err(catalog)?
                    .is_none()
            {
                // Original pending plan isn't complete. An earlier successful
                // group must not truncate this potentially written tail.
                return Err(restricted());
            }
            (prefix, guarded)
        };
        let leader = &prefix.leader;
        if guarded
            && !Box::pin(self.recover_pending_paged_registration_with_prefix(
                leader,
                route,
                epoch,
                reservation,
                device,
                Some(&prefix),
            ))
            .await?
        {
            return Err(restricted());
        }
        let (members, expected_files) = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            registered_at(&tr, &prefix, route, epoch, reservation)
                .await
                .map_err(catalog)?
        };
        let strict = prefix.proof.has_shared
            .then(|| crate::managed_catalog::reservation::body_admission::shared_records::SharedCheckpointTransport::new(device))
            .transpose()?;
        let device: &dyn ScsiTransport = strict
            .as_ref()
            .map_or(device, |transport| transport as &dyn ScsiTransport);
        let handle = device
            .guarded_handle_id()
            .ok_or(TapeError::ReadIntegrity("后继分页原设备通道缺失"))?;
        let _pin = device.pin_guarded_lane(Some(handle))?;
        let mut volume = LtfsVolume::mount_for_deferred_recovery(device, reservation)?;
        let refs = member_refs(&members);
        let mut physical_files = 0u64;
        volume.index().walk_files(|_, _| physical_files += 1);
        if physical_files
            .checked_add(prefix.proof.files)
            .and_then(|files| {
                files.checked_add(refs.iter().map(|(_, debt)| debt.added_files()).sum())
            })
            != Some(expected_files)
        {
            return Err(restricted());
        }
        // Reconstruct the complete earlier prefix in bounded original-group
        // transactions and the exact latest original before physical readback.
        let recovery = Box::pin(prefix.recovery_with_latest(
            self,
            &mut volume,
            &refs,
            route,
            epoch,
            reservation,
        ))
        .await?;
        let mut authorization = Ok(());
        let restored =
            volume.restore_previously_persisted_deferred_body_with_admission(recovery, || {
                authorization = futures_executor::block_on(tokio::task::unconstrained(async {
                    prefix
                        .require_all_at(self, route, epoch, reservation)
                        .await?;
                    let tr = self.db.create_trx().map_err(CatalogError::from)?;
                    let (current, files) =
                        registered_at(&tr, &prefix, route, epoch, reservation).await?;
                    require_same_group(&members, &current)?;
                    if files != expected_files {
                        return Err(CatalogError::OwnerFenced);
                    }
                    Ok(())
                }));
                authorization.is_ok()
            })?;
        authorization.map_err(catalog)?;
        if !restored {
            return Err(restricted());
        }
        let witness = volume.paged_registration_witness(reservation)?;
        let source = debt::ordered_source_proof(&member_refs(&members)).map_err(catalog)?;
        let lane = debt::directory_overlay::TypedPublicationLane::capture(device, source)
            .map_err(catalog)?
            .with_later_prefix(&prefix);
        volume.require_paged_registration_witness(&witness)?;
        self.publish_typed_deferred_group(leader, route, epoch, reservation, &lane)
            .await
            .map_err(catalog)?;
        if let Some(transport) = &strict {
            transport.check()?;
        }
        Ok(())
    }
}

#[cfg(test)]
impl ManagedCatalog {
    /// Stop at the real registered-original boundary to model a process dying
    /// before the typed directory marker. The next owner uses normal recovery.
    pub(crate) async fn fixture_later_registration_before_marker(
        &self,
        first: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn ScsiTransport,
    ) -> TapeResult<()> {
        let prefix = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            LaterRecoveryPrefix::capture_at(&tr, first)
                .await
                .map_err(catalog)?
                .ok_or_else(restricted)?
        };
        if !self
            .recover_pending_paged_registration_with_prefix(
                &prefix.leader,
                route,
                epoch,
                reservation,
                device,
                Some(&prefix),
            )
            .await?
        {
            return Err(restricted());
        }
        Ok(())
    }
}
