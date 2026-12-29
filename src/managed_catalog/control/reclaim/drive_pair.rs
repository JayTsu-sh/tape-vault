//! Bind the original reclaim to two independently fenced device actors on one node.
use super::*;
use crate::managed_catalog::drive_ownership::{Phase, current, owner_key};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReclaimPairClaim {
    pub(crate) source: DeviceClaim,
    pub(crate) destination: DeviceClaim,
}

#[derive(Clone, Debug)]
pub(crate) struct DriveReclaimWork {
    pub(crate) reservation: ReclaimReservation,
    pub(crate) layout: ReclaimLayout,
    pub(crate) claim: ReclaimPairClaim,
}

pub(in crate::managed_catalog) async fn reserved_volume_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    drive: &str,
) -> Result<Option<Uuid>> {
    let Some(raw) = tr.get(&layout::gate(ns, serial), false).await? else {
        return Ok(None);
    };
    let layout = ReclaimLayout::decode(&raw)?;
    Ok([layout.source, layout.destination]
        .into_iter()
        .find(|binding| binding.drive_serial == drive)
        .map(|binding| binding.volume))
}

pub(in crate::managed_catalog) async fn has_layout_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<bool> {
    tr.get(&layout::gate(ns, serial), false)
        .await?
        .map(|raw| ReclaimLayout::decode(&raw))
        .transpose()
        .map(|layout| layout.is_some())
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    epoch: u64,
    claim: ReclaimPairClaim,
    source_ready: bool,
    destination_ready: bool,
}

fn key(reservation: &ReclaimReservation) -> Vec<u8> {
    let mut key = reservation.journal_key();
    key.push(b'd');
    key
}

pub(super) fn clear_at(tr: &Transaction, reservation: &ReclaimReservation) {
    tr.clear(&key(reservation));
}

async fn read_at(tr: &Transaction, reservation: &ReclaimReservation) -> Result<Option<Pair>> {
    let Some(raw) = tr.get(&key(reservation), false).await? else {
        return Ok(None);
    };
    let pair: Pair =
        serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("回收双驱执行记录无效"))?;
    pair.claim.source.validate()?;
    pair.claim.destination.validate()?;
    if pair.claim.source.node != pair.claim.destination.node
        || !volume_write_binding::is_drive_epoch(pair.epoch)
    {
        return Err(CatalogError::Corrupt("回收双驱节点或执行代次无效"));
    }
    Ok(Some(pair))
}

async fn require_pair_at(
    tr: &Transaction,
    reservation: &ReclaimReservation,
    claim: ReclaimPairClaim,
) -> Result<()> {
    if claim.source.node != claim.destination.node {
        return Err(CatalogError::OwnerFenced);
    }
    let serial = reservation.serial();
    let ns = routing::require_drive_ha_namespace(tr, serial, reservation.route).await?;
    if !management::handoff::drive::allow_inflight(tr, ns, serial).await? {
        return Err(CatalogError::OwnerFenced);
    }
    management::handoff::drive::require_unsealed(tr, ns, serial).await?;
    let layout = layout::at(tr, reservation)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    layout.require_resource_scope_at(tr, reservation).await?;
    for (binding, claim) in [
        (&layout.source, claim.source),
        (&layout.destination, claim.destination),
    ] {
        management::handoff::drive::require_device_at(tr, ns, serial, &binding.drive_serial)
            .await?;
        if require_maintenance_drive_at(tr, ns, serial, binding).await? != claim {
            return Err(CatalogError::OwnerFenced);
        }
    }
    Ok(())
}

fn require_original_mount(
    record: drive_ownership::Record,
    binding: &ReclaimDriveBinding,
) -> Result<()> {
    if record.identity_wait {
        return Err(CatalogError::PoolBusy);
    }
    if record
        .recall_mount
        .is_some_and(|m| m.volume != binding.volume || m.address != binding.address)
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

pub(super) async fn require_maintenance_drive_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    binding: &ReclaimDriveBinding,
) -> Result<DeviceClaim> {
    let record = current(tr, &owner_key(ns, serial, &binding.drive_serial))
        .await?
        .ok_or(CatalogError::Incomplete)?;
    require_original_mount(record, binding)?;
    if !write_isolation::drive_eligible_at(tr, &binding.drive_serial, record.claim.node).await? {
        return Err(CatalogError::OwnerFenced);
    }
    write_isolation::require_volume_at(tr, binding.volume).await?;
    match record.phase {
        Phase::Idle => {}
        Phase::Reading { volume } | Phase::Draining { volume } if volume == binding.volume => {}
        _ => return Err(CatalogError::PoolBusy),
    }
    let policy = management::extensions::settings(tr, ns, &binding.drive_serial).await?;
    if policy["enabled"] != true
        || !policy["role"]
            .as_str()
            .is_some_and(|role| role.contains('m'))
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(record.claim)
}

pub(super) async fn require_execution_at(
    tr: &Transaction,
    reservation: &ReclaimReservation,
    owner: u64,
) -> Result<()> {
    if !volume_write_binding::is_drive_epoch(owner) {
        return routing::require_runtime_active_owner(
            tr,
            reservation.serial(),
            reservation.route,
            owner,
        )
        .await
        .map(|_| ());
    }
    let pair = read_at(tr, reservation)
        .await?
        .filter(|pair| pair.epoch == owner && pair.source_ready && pair.destination_ready)
        .ok_or(CatalogError::OwnerFenced)?;
    require_pair_at(tr, reservation, pair.claim).await
}

pub(super) async fn mounted_at(
    tr: &Transaction,
    parent: &ReclaimReservation,
    drive: &str,
    claim: DeviceClaim,
    volume: Uuid,
) -> Result<bool> {
    let key = owner_key(parent.namespace(), parent.serial(), drive);
    Ok(current(tr, &key).await?.is_some_and(|record| {
        !record.identity_wait
            && record.claim == claim
            && record.phase == (Phase::Reading { volume })
    }))
}

#[tokio::test]
#[ignore = "需要独立 FDB_TEST_CLUSTER，不执行真实格式化"]
async fn reclaim_retained_mount_rebinds_volume_without_changing_cartridge() {
    use crate::managed_catalog::drive_ownership::{RecallMount, Record, store};
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let tr = catalog.db.create_trx().unwrap();
    let ns = Uuid::new_v4();
    let binding = ReclaimDriveBinding {
        drive_serial: "DRV".into(),
        barcode: "R001L8".into(),
        volume: Uuid::new_v4(),
        address: 12,
        home: 2,
        revision: 1,
    };
    let key = owner_key(ns, "LIB", "DRV");
    let mount = RecallMount {
        volume: binding.volume,
        address: binding.address,
        identity: Some(Uuid::new_v4()),
    };
    let record = Record {
        claim: DeviceClaim { node: 1, round: 31 },
        phase: Phase::Reading {
            volume: binding.volume,
        },
        densities: 1,
        write_densities: 1,
        write_after_unix_ms: None,
        recall_mount: Some(mount),
        identity_wait: true,
    };
    store(&tr, &key, record).unwrap();
    assert!(matches!(
        require_maintenance_drive_at(&tr, ns, "LIB", &binding).await,
        Err(CatalogError::PoolBusy)
    ));
    let output = Uuid::new_v4();
    let next = Phase::Reading { volume: output };
    assert!(finish_mount_at(&tr, &key, record, &binding, next).is_err());
    let ready = Record {
        identity_wait: false,
        ..record
    };
    let mut wrong = binding.clone();
    wrong.address += 1;
    assert!(finish_mount_at(&tr, &key, ready, &wrong, next).is_err());
    wrong = binding.clone();
    wrong.volume = Uuid::new_v4();
    assert!(finish_mount_at(&tr, &key, ready, &wrong, next).is_err());
    assert_eq!(current(&tr, &key).await.unwrap(), Some(record));
    store(&tr, &key, ready).unwrap();
    finish_mount_at(&tr, &key, ready, &binding, next).unwrap();
    tr.commit().await.unwrap();
    let tr = catalog.db.create_trx().unwrap();
    let updated = current(&tr, &key).await.unwrap().unwrap();
    assert_eq!(updated.phase, next);
    assert_eq!(
        updated.recall_mount,
        Some(RecallMount {
            volume: output,
            ..mount
        })
    );
    let after = ReclaimDriveBinding {
        volume: output,
        ..binding
    };
    finish_mount_at(&tr, &key, updated, &after, Phase::Idle).unwrap();
    assert!(
        current(&tr, &key)
            .await
            .unwrap()
            .unwrap()
            .recall_mount
            .is_none()
    );
}

pub(super) async fn finish_drives_at(
    tr: &Transaction,
    parent: &ReclaimReservation,
    owner: u64,
    output: Uuid,
    source_returned: bool,
) -> Result<()> {
    require_execution_at(tr, parent, owner).await?;
    let layout = layout::at(tr, parent)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let pair = read_at(tr, parent).await?.ok_or(CatalogError::Incomplete)?;
    for (binding, claim, phase) in [
        (
            &layout.source,
            pair.claim.source,
            if source_returned {
                Phase::Idle
            } else {
                Phase::Reading { volume: output }
            },
        ),
        (
            &layout.destination,
            pair.claim.destination,
            Phase::Reading {
                volume: layout.destination.volume,
            },
        ),
    ] {
        let key = owner_key(parent.namespace(), parent.serial(), &binding.drive_serial);
        let record = current(tr, &key)
            .await?
            .filter(|record| record.claim == claim)
            .ok_or(CatalogError::OwnerFenced)?;
        finish_mount_at(tr, &key, record, binding, phase)?;
        volume_write_binding::retire_evicted_writer(tr, parent.namespace(), binding.volume);
    }
    Ok(())
}

fn finish_mount_at(
    tr: &Transaction,
    key: &[u8],
    mut record: drive_ownership::Record,
    binding: &ReclaimDriveBinding,
    phase: Phase,
) -> Result<()> {
    require_original_mount(record, binding)?;
    // FORMAT changes the logical volume, not the cartridge or its address.
    if let (Some(mount), Phase::Reading { volume }) = (&mut record.recall_mount, phase) {
        mount.volume = volume;
    }
    record.phase = phase;
    drive_ownership::store(tr, key, record)
}

pub(in crate::managed_catalog) async fn require_actor_at(
    tr: &Transaction,
    reservation: &ReclaimReservation,
    owner: u64,
    drive: &str,
    claim: DeviceClaim,
) -> Result<()> {
    let pair = read_at(tr, reservation)
        .await?
        .filter(|pair| pair.epoch == owner && pair.source_ready && pair.destination_ready)
        .ok_or(CatalogError::OwnerFenced)?;
    require_pair_at(tr, reservation, pair.claim).await?;
    let layout = layout::at(tr, reservation)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if (layout.source.drive_serial != drive || pair.claim.source != claim)
        && (layout.destination.drive_serial != drive || pair.claim.destination != claim)
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn require_actor_volume_at(
    tr: &Transaction,
    parent: &ReclaimReservation,
    owner: u64,
    drive: &str,
    claim: DeviceClaim,
    volume: Uuid,
) -> Result<()> {
    require_actor_at(tr, parent, owner, drive, claim).await?;
    let layout = layout::at(tr, parent)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if [&layout.source, &layout.destination]
        .into_iter()
        .any(|binding| binding.drive_serial == drive && binding.volume == volume)
    {
        Ok(())
    } else {
        Err(CatalogError::OwnerFenced)
    }
}

async fn retained_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    route: ActiveLibraryRoute,
) -> Result<Option<(ReclaimReservation, ReclaimLayout)>> {
    let Some(raw) = tr.get(&layout::gate(ns, serial), false).await? else {
        return Ok(None);
    };
    let layout = ReclaimLayout::decode(&raw)?;
    let current = management::exclusion::current_at(tr, ns, serial)
        .await?
        .filter(|value| value["kind"] == "media-reclaim")
        .ok_or(CatalogError::Corrupt("回收布局缺少原互斥预约"))?;
    let epoch = current["epoch"].as_u64().expect("已验证请求代次");
    let operation = Uuid::parse_str(current["operation"].as_str().expect("已验证请求身份"))
        .expect("已验证原 UUID");
    let raw = tr
        .get(&parent_journal_key(ns, epoch, operation), false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let saved = decode(&raw)?;
    let reservation = ReclaimReservation {
        route,
        intent: saved["intent"].clone(),
    };
    validate_parent_intent(&reservation.intent)?;
    record_with_current_claim_at(tr, &reservation).await?;
    if layout::at(tr, &reservation).await?.as_ref() != Some(&layout) {
        return Err(CatalogError::Corrupt("回收双驱原布局已改变"));
    }
    Ok(Some((reservation, layout)))
}

// A sealed, reformatted source may already have left its drive. This
// checkpoint only permits recovery, never publication or a new command.
pub(in crate::managed_catalog) async fn returning_source_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    route: ActiveLibraryRoute,
    drive: &str,
) -> Result<bool> {
    let Some((parent, layout)) = retained_at(tr, ns, serial, route).await? else {
        return Ok(false);
    };
    Ok(layout.source.drive_serial == drive
        && parent.spec().unassign()
        && tr
            .get(&format::home::empty_key(&parent), false)
            .await?
            .is_some())
}

pub(in crate::managed_catalog) async fn is_reclaim_destination_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    owner: u64,
    volume: Uuid,
) -> Result<bool> {
    if !has_layout_at(tr, ns, serial).await? {
        return Ok(false);
    }
    let (route, _, _) = routing::require_expected_active_route(tr, serial, None).await?;
    if route.route.namespace != ns || !routing::drive_mode_at(tr, serial).await? {
        return Ok(false);
    }
    let Some((parent, layout)) = retained_at(tr, ns, serial, route).await? else {
        return Ok(false);
    };
    if layout.destination.volume != volume {
        return Ok(false);
    }
    match require_execution_at(tr, &parent, owner).await {
        Ok(()) => Ok(true),
        Err(error)
            if matches!(
                error.domain(),
                CatalogError::OwnerFenced | CatalogError::Incomplete | CatalogError::PoolBusy
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

impl ManagedCatalog {
    pub(crate) async fn reclaim_changer_work(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
    ) -> Result<Option<(ReclaimReservation, ReclaimLayout, u64)>> {
        let tr = self.db.create_trx()?;
        let ns = ReclaimStarter::Changer(claim)
            .namespace(&tr, serial, route)
            .await?;
        let Some((reservation, layout)) = retained_at(&tr, ns, serial, route).await? else {
            return Ok(None);
        };
        let Some(pair) = read_at(&tr, &reservation)
            .await?
            .filter(|pair| pair.source_ready && pair.destination_ready)
        else {
            return Ok(None);
        };
        match require_pair_at(&tr, &reservation, pair.claim).await {
            Ok(()) => Ok(Some((reservation, layout, pair.epoch))),
            Err(error)
                if matches!(
                    error.domain(),
                    CatalogError::OwnerFenced | CatalogError::PoolBusy | CatalogError::Incomplete
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn require_reclaim_changer_claim(
        &self,
        reservation: &ReclaimReservation,
        owner: u64,
        claim: DeviceClaim,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        ReclaimStarter::Changer(claim)
            .namespace(&tr, reservation.serial(), reservation.route)
            .await?;
        require_execution_at(&tr, reservation, owner).await
    }

    pub(crate) async fn colocated_reclaim_work(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        node: u8,
    ) -> Result<Option<DriveReclaimWork>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        let Some((reservation, layout)) = retained_at(&tr, ns, serial, route).await? else {
            return Ok(None);
        };
        let pair = tokio::try_join!(
            require_maintenance_drive_at(&tr, ns, serial, &layout.source),
            require_maintenance_drive_at(&tr, ns, serial, &layout.destination),
        );
        match pair {
            Ok((source, destination)) if source.node == node && destination.node == node => {
                Ok(Some(DriveReclaimWork {
                    reservation,
                    layout,
                    claim: ReclaimPairClaim {
                        source,
                        destination,
                    },
                }))
            }
            Ok(_) | Err(CatalogError::PoolBusy | CatalogError::Incomplete) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn reclaim_pair_loaded(
        &self,
        parent: &ReclaimReservation,
        owner: u64,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        require_execution_at(&tr, parent, owner).await?;
        if mechanics::reclaim_command_at(&tr, parent, owner)
            .await?
            .is_some()
        {
            return Ok(false);
        }
        let layout = layout::at(&tr, parent)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let pair = read_at(&tr, parent)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        for (binding, claim) in [
            (&layout.source, pair.claim.source),
            (&layout.destination, pair.claim.destination),
        ] {
            if !mounted_at(&tr, parent, &binding.drive_serial, claim, binding.volume).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) async fn reclaim_drive_loaded(
        &self,
        parent: &ReclaimReservation,
        owner: u64,
        drive: &str,
        claim: DeviceClaim,
        volume: Uuid,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        require_actor_volume_at(&tr, parent, owner, drive, claim, volume).await?;
        mounted_at(&tr, parent, drive, claim, volume).await
    }

    pub(crate) async fn reclaim_actor_mount(
        &self,
        reservation: &ReclaimReservation,
        owner: u64,
        drive: &str,
        claim: DeviceClaim,
    ) -> Result<Option<drive_ownership::RecallMount>> {
        let tr = self.db.create_trx()?;
        require_actor_at(&tr, reservation, owner, drive, claim).await?;
        Ok(current(
            &tr,
            &owner_key(reservation.namespace(), reservation.serial(), drive),
        )
        .await?
        .ok_or(CatalogError::OwnerFenced)?
        .recall_mount)
    }

    pub(crate) async fn require_reclaim_drive_claim(
        &self,
        reservation: &ReclaimReservation,
        owner: u64,
        drive: &str,
        claim: DeviceClaim,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        require_actor_at(&tr, reservation, owner, drive, claim).await
    }

    pub(crate) async fn require_reclaim_source_drive_claim(
        &self,
        reservation: &ReclaimReservation,
        owner: u64,
        drive: &str,
        claim: DeviceClaim,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        require_actor_at(&tr, reservation, owner, drive, claim).await?;
        let layout = layout::at(&tr, reservation)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if layout.source.drive_serial != drive {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(())
    }

    pub(crate) async fn require_reclaim_destination_drive_claim(
        &self,
        reservation: &ReclaimReservation,
        owner: u64,
        drive: &str,
        claim: DeviceClaim,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        require_actor_at(&tr, reservation, owner, drive, claim).await?;
        let layout = layout::at(&tr, reservation)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if layout.destination.drive_serial != drive {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(())
    }

    /// Bind current drive claims to the original operation, without dispatching
    /// device commands. The individual workers still check their lease and PR.
    pub(crate) async fn claim_reclaim_drive_pair(
        &self,
        reservation: &ReclaimReservation,
        claim: ReclaimPairClaim,
    ) -> Result<u64> {
        claim.source.validate()?;
        claim.destination.validate()?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        require_pair_at(&tr, reservation, claim).await?;
                        let mut parent = record_with_current_claim_at(&tr, reservation).await?;
                        let previous = read_at(&tr, reservation).await?;
                        if let Some(previous) = &previous {
                            if parent["owner_epoch"] != previous.epoch {
                                return Err(CatalogError::Corrupt("回收父任务与原双驱代次不符"));
                            }
                            if previous.claim == claim {
                                return Ok(previous.epoch);
                            }
                        }
                        let previous = parent["owner_epoch"]
                            .as_u64()
                            .ok_or(CatalogError::Corrupt("回收父代次无效"))?;
                        let (counter, epoch) =
                            volume_write_binding::next_epoch_at(&tr, reservation.namespace())
                                .await?;
                        if epoch <= previous {
                            return Err(CatalogError::Corrupt("回收执行代次超出写驱代次计数"));
                        }
                        let pair = serde_json::to_vec(&Pair {
                            epoch,
                            claim,
                            source_ready: false,
                            destination_ready: false,
                        })
                        .map_err(|error| CatalogError::Cache(error.to_string()))?;
                        let (request, mut task) = management::task_for_identity(
                            &tr,
                            reservation.serial(),
                            reservation.namespace(),
                            reservation.intent["epoch"]
                                .as_u64()
                                .expect("原回收任务已验证"),
                            Uuid::parse_str(
                                reservation.intent["operation"]
                                    .as_str()
                                    .expect("原回收任务已验证"),
                            )
                            .expect("原回收任务 UUID 已验证"),
                        )
                        .await?;
                        if task["status"] != "running"
                            || task["owner_epoch"] != previous
                            || request.value()["change"] != parent["intent"]["change"]
                        {
                            return Err(CatalogError::Corrupt("回收父任务与原管理回执不符"));
                        }
                        task["owner_epoch"] = json!(epoch);
                        management::write_task(&tr, &request, &task)
                            .await
                            .map_err(notifications::atomic_error)?;
                        parent["owner_epoch"] = json!(epoch);
                        tr.set(&reservation.journal_key(), parent.to_string().as_bytes());
                        tr.set(&key(reservation), &pair);
                        tr.set(&counter, &epoch.to_be_bytes());
                        Ok(epoch)
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn confirm_reclaim_drive_permission(
        &self,
        reservation: &ReclaimReservation,
        owner: u64,
        drive: &str,
        claim: DeviceClaim,
    ) -> Result<bool> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let mut pair = read_at(&tr, reservation)
                            .await?
                            .filter(|pair| pair.epoch == owner)
                            .ok_or(CatalogError::OwnerFenced)?;
                        require_pair_at(&tr, reservation, pair.claim).await?;
                        let layout = layout::at(&tr, reservation)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        let ready =
                            if layout.source.drive_serial == drive && pair.claim.source == claim {
                                &mut pair.source_ready
                            } else if layout.destination.drive_serial == drive
                                && pair.claim.destination == claim
                            {
                                &mut pair.destination_ready
                            } else {
                                return Err(CatalogError::OwnerFenced);
                            };
                        if !*ready {
                            *ready = true;
                            let raw = serde_json::to_vec(&pair)
                                .map_err(|error| CatalogError::Cache(error.to_string()))?;
                            tr.set(&key(reservation), &raw);
                        }
                        Ok(pair.source_ready && pair.destination_ready)
                    }
                    .await,
                )
            })
            .await?
    }
}
