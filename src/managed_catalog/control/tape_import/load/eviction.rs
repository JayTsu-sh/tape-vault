use super::*;
use crate::managed_catalog::drive_ownership::{self, Phase, current, owner_key, store};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DriveUnload {
    #[serde(with = "uuid_text")]
    command: Uuid,
    original: DeviceClaim,
    pub(super) observed: Option<DeviceClaim>,
}

pub(crate) struct DriveIntakeEviction {
    pub(crate) operation: Uuid,
    pub(crate) volume: Uuid,
    pub(crate) writer: Option<u64>,
    pub(crate) command: Option<Uuid>,
    pub(crate) unloaded: bool,
}

async fn require_victim_at(
    tr: &Transaction,
    import: &TapeImport,
    plan: &TapeImportEvictionPlan,
) -> Result<()> {
    let serial = import.serial();
    let ns = import.request().namespace();
    let placement = verified_placement(tr, plan.volume)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let assignment = ManagedCatalog::verified_assignment(tr, serial, &plan.barcode).await?;
    if placement.namespace != ns
        || placement.library_serial != serial
        || placement.pool_id != plan.pool
        || placement.barcode != plan.barcode
        || !assignment
            .as_ref()
            .is_some_and(|value| value.volume_id == Some(plan.volume) && value.allows_io())
        || ManagedCatalog::native_device_home_at(tr, ns, serial, &plan.barcode, assignment.as_ref())
            .await?
            .is_some_and(|home| home != plan.home)
    {
        return Err(CatalogError::OwnerFenced);
    }
    management::moves::onboard_homes::require_slot_available(tr, ns, serial, plan.home, None)
        .await?;
    selected_pool::require_home_available(tr, ns, serial, plan.home, None).await
}

fn eviction_volume(record: drive_ownership::Record, address: u16) -> Option<Uuid> {
    match record.phase {
        Phase::Reading { volume }
            if !record.identity_wait
                && record
                    .recall_mount
                    .is_none_or(|m| m.address == address && m.volume == volume) =>
        {
            Some(volume)
        }
        _ => None,
    }
}

fn inspect_original(
    mut owner: drive_ownership::Record,
    volume: Uuid,
    address: u16,
) -> Result<drive_ownership::Record> {
    if owner.identity_wait
        || owner.loaded_volume() != Some(volume)
        || owner
            .recall_mount
            .is_some_and(|m| m.address != address || m.volume != volume)
        || !matches!(
            owner.phase,
            Phase::Reading { .. } | Phase::Inspecting { .. }
        )
    {
        return Err(CatalogError::OwnerFenced);
    }
    owner.phase = Phase::Inspecting { volume };
    Ok(owner)
}

#[tokio::test]
#[ignore = "需要独立 FDB_TEST_CLUSTER"]
async fn inspection_holds_original_mount_until_publication_or_reverification() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let ns = Uuid::new_v4();
    let volume = Uuid::new_v4();
    let mount = drive_ownership::RecallMount {
        address: 12,
        volume,
        identity: Some(Uuid::new_v4()),
    };
    let original = drive_ownership::Record {
        claim: DeviceClaim { node: 1, round: 21 },
        phase: Phase::Reading { volume },
        densities: 1,
        write_densities: 1,
        write_after_unix_ms: None,
        recall_mount: Some(mount),
        identity_wait: false,
    };
    let key = owner_key(ns, "LIB", "DRV");
    assert_eq!(eviction_volume(original, 12), Some(volume));
    assert_eq!(eviction_volume(original, 13), None);
    let paused = drive_ownership::Record {
        identity_wait: true,
        ..original
    };
    assert_eq!(eviction_volume(paused, 12), None);
    assert!(inspect_original(paused, volume, 12).is_err());
    assert!(inspect_original(original, volume, 13).is_err());
    let inspecting = inspect_original(original, volume, 12).unwrap();
    assert_eq!(eviction_volume(inspecting, 12), None);
    assert_eq!(
        inspect_original(inspecting, volume, 12).unwrap(),
        inspecting
    );
    let tr = catalog.db.create_trx().unwrap();
    store(&tr, &key, inspecting).unwrap();
    tr.commit().await.unwrap();
    let tr = catalog.db.create_trx().unwrap();
    let saved = current(&tr, &key).await.unwrap().unwrap();
    assert_eq!(saved.recall_mount, Some(mount));
    assert_eq!(saved.loaded_volume(), Some(volume));
    assert!(
        drive_ownership::end_inspection_at(&tr, ns, "LIB", "DRV", Uuid::new_v4())
            .await
            .is_err()
    );
    assert_eq!(current(&tr, &key).await.unwrap(), Some(inspecting));
    for _ in 0..2 {
        drive_ownership::end_inspection_at(&tr, ns, "LIB", "DRV", volume)
            .await
            .unwrap();
        assert_eq!(current(&tr, &key).await.unwrap(), Some(paused));
    }
    tr.commit().await.unwrap();
}

pub(super) async fn require_original_drive_at(
    tr: &Transaction,
    import: &TapeImport,
    plan: &TapeImportLoadPlan,
) -> Result<()> {
    let ns = import.request().namespace();
    let serial = import.serial();
    if let Some(victim) = &plan.eviction {
        require_victim_at(tr, import, victim).await?;
        if !current(tr, &owner_key(ns, serial, &victim.drive_serial))
            .await?
            .is_some_and(|record| eviction_volume(record, victim.source) == Some(victim.volume))
        {
            return Err(CatalogError::PoolBusy);
        }
        if victim.drive_serial == plan.drive_serial {
            return Ok(());
        }
    }
    let mounted = if plan.source == plan.destination {
        import.assigned_volume()?
    } else {
        None
    };
    if !current(tr, &owner_key(ns, serial, &plan.drive_serial))
        .await?
        .is_some_and(|record| {
            !record.identity_wait
                && (record.phase == Phase::Idle
                    || mounted.is_some_and(|volume| {
                        eviction_volume(record, plan.destination) == Some(volume)
                    }))
        })
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

pub(super) async fn require_unloaded_at(
    tr: &Transaction,
    import: &TapeImport,
    record: &Record,
) -> Result<()> {
    let victim = record
        .plan
        .eviction
        .as_ref()
        .ok_or(CatalogError::Incomplete)?;
    let proved = record
        .drive_unload
        .and_then(|unload| unload.observed)
        .ok_or(CatalogError::Incomplete)?;
    require_victim_at(tr, import, victim).await?;
    if !current(
        tr,
        &owner_key(
            import.request().namespace(),
            import.serial(),
            &victim.drive_serial,
        ),
    )
    .await?
    .is_some_and(|record| {
        record.claim == proved
            && record.phase
                == (Phase::Draining {
                    volume: victim.volume,
                })
    }) {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

pub(super) async fn confirm_return_at(
    tr: &Transaction,
    import: &TapeImport,
    record: &Record,
) -> Result<()> {
    let victim = record
        .plan
        .eviction
        .as_ref()
        .ok_or(CatalogError::Incomplete)?;
    if record
        .drive_unload
        .and_then(|unload| unload.observed)
        .is_none()
    {
        return Err(CatalogError::Incomplete);
    }
    let ns = import.request().namespace();
    let key = owner_key(ns, import.serial(), &victim.drive_serial);
    let owner = current(tr, &key)
        .await?
        .filter(|record| {
            record.phase
                == (Phase::Draining {
                    volume: victim.volume,
                })
        })
        .ok_or(CatalogError::OwnerFenced)?;
    store(
        tr,
        &key,
        drive_ownership::Record {
            phase: Phase::Idle,
            ..owner
        },
    )?;
    volume_write_binding::retire_evicted_writer(tr, ns, victim.volume);
    Ok(())
}

async fn retained_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
) -> Result<Option<(TapeImport, Record)>> {
    let ns = routing::require_expected_active_namespace(tr, serial, Some(route)).await?;
    if !routing::drive_mode_at(tr, serial).await? {
        return Ok(None);
    }
    let Some(task) = management::moves::pending_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    if task["request"]["change"]["kind"] != "media-import" {
        return Ok(None);
    }
    let Some(changer) = drive_ownership::recall::ready_changer_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    let import = TapeImport {
        request: ManagementRequest::parse(task["request"].clone())?,
        route,
        refresh: None,
        actor: MediaActor::Changer(changer),
    };
    let Some(record) = read_at(tr, &import).await? else {
        return Ok(None);
    };
    Ok(Some((import, record)))
}

pub(in crate::managed_catalog::control) async fn refresh_volume_at(
    tr: &Transaction,
    import: &TapeImport,
    drive: &str,
) -> Result<Option<Uuid>> {
    let Some(record) = read_at(tr, import).await?.filter(|record| {
        record.plan.drive_serial == drive && record.plan.source == record.plan.destination
    }) else {
        return Ok(None);
    };
    if !matches!(
        record.phase,
        TapeImportLoadPhase::Planned
            | TapeImportLoadPhase::Moved
            | TapeImportLoadPhase::LoadIssued
            | TapeImportLoadPhase::Loaded
    ) {
        return Err(CatalogError::Corrupt("在位刷新机械阶段不符"));
    }
    refresh::load(tr, import)
        .await?
        .map(|value| value.volume())
        .transpose()
}

pub(in crate::managed_catalog::control) async fn require_refresh_quiet_at(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
) -> Result<()> {
    node_attempts::require_no_pending_at(tr, volume).await?;
    let (_, old) = active_volume::observed_at(tr, serial, volume).await?;
    volume_write_binding::require_settled_eviction(tr, serial, volume, old).await
}

async fn unload_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    drive: &str,
    claim: DeviceClaim,
) -> Result<Option<(TapeImport, Record, drive_ownership::Record, bool)>> {
    let Some((import, record)) = retained_at(tr, serial, route).await? else {
        return Ok(None);
    };
    let Some(plan) = record
        .plan
        .eviction
        .as_ref()
        .filter(|plan| plan.drive_serial == drive)
    else {
        return Ok(None);
    };
    if record.phase != TapeImportLoadPhase::Planned {
        return Ok(None);
    }
    let MediaActor::Changer(changer) = import.actor else {
        unreachable!("原生机械手导入")
    };
    let state = pending_state(tr, &import, changer.round).await?;
    require_plan_scope(tr, &import, &record.plan).await?;
    require_victim_at(tr, &import, plan).await?;
    let key = owner_key(import.request().namespace(), serial, drive);
    let phase = if record.drive_unload.is_some() {
        Phase::Draining {
            volume: plan.volume,
        }
    } else {
        Phase::Reading {
            volume: plan.volume,
        }
    };
    let owner = current(tr, &key)
        .await?
        .filter(|record| !record.identity_wait && record.claim == claim && record.phase == phase)
        .ok_or(CatalogError::OwnerFenced)?;
    let abort = state["abort"] == true;
    Ok(Some((import, record, owner, abort)))
}

pub(in crate::managed_catalog) async fn draining_volume_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    drive: &str,
) -> Result<Option<Uuid>> {
    Ok(retained_at(tr, serial, route)
        .await?
        .and_then(|(_, record)| {
            if !matches!(
                record.phase,
                TapeImportLoadPhase::Planned | TapeImportLoadPhase::EvictionIssued
            ) || record.drive_unload.is_none()
            {
                return None;
            }
            record
                .plan
                .eviction
                .filter(|plan| plan.drive_serial == drive)
                .map(|plan| plan.volume)
        }))
}

impl ManagedCatalog {
    /// The drive has verified the loaded label. Only suspend its old logical
    /// mount here. The refresh protocol will validate and publish the new index.
    pub(crate) async fn begin_in_place_refresh(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
        volume: Uuid,
    ) -> Result<bool> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let Some((mut import, record)) = retained_at(&tr, serial, route).await?
                        else {
                            return Ok(false);
                        };
                        if record.phase != TapeImportLoadPhase::Moved
                            || record.plan.drive_serial != drive
                            || record.plan.source != record.plan.destination
                        {
                            return Ok(false);
                        }
                        import.refresh = refresh::load(&tr, &import).await?;
                        if import.assigned_volume()? != Some(volume) {
                            return Ok(false);
                        }
                        let MediaActor::Changer(changer) = import.actor else {
                            unreachable!("原生机械手导入")
                        };
                        pending_state(&tr, &import, changer.round).await?;
                        let ns = import.request().namespace();
                        let key = owner_key(ns, serial, drive);
                        let owner = current(&tr, &key)
                            .await?
                            .filter(|owner| owner.claim == claim)
                            .ok_or(CatalogError::OwnerFenced)?;
                        let inspecting = inspect_original(owner, volume, record.plan.destination)?;
                        if owner == inspecting {
                            return Ok(true);
                        }
                        require_refresh_quiet_at(&tr, serial, volume).await?;
                        store(&tr, &key, inspecting)?;
                        volume_write_binding::retire_evicted_writer(&tr, ns, volume);
                        Ok(true)
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn in_place_refresh_pending(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        volume: Uuid,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        let Some((import, record)) = retained_at(&tr, serial, route).await? else {
            return Ok(false);
        };
        Ok(record.phase == TapeImportLoadPhase::Moved
            && refresh_volume_at(&tr, &import, drive).await? == Some(volume))
    }
    pub(crate) async fn native_intake_eviction_candidate(
        &self,
        import: &TapeImport,
        round: u64,
        drive: &str,
        at: u16,
        barcode: &str,
        map: &crate::changer::element::ElementAddressMap,
    ) -> Result<Option<TapeImportEvictionPlan>> {
        let tr = self.db.create_trx()?;
        let state = state(&tr, import, round).await?;
        if state["abort"] == true {
            return Ok(None);
        }
        let serial = import.serial();
        let ns = import.request().namespace();
        let Some(volume) = current(&tr, &owner_key(ns, serial, drive))
            .await?
            .and_then(|r| eviction_volume(r, at))
        else {
            return Ok(None);
        };
        let Some(placement) = verified_placement(&tr, volume).await? else {
            return Ok(None);
        };
        let assignment = ManagedCatalog::verified_assignment(&tr, serial, barcode).await?;
        let Some(home) = management::shared_ie::history::mounted_home(
            &tr,
            ns,
            serial,
            barcode,
            import.request().logical_library(),
            map,
            assignment.as_ref(),
        )
        .await?
        else {
            return Ok(None);
        };
        let plan = TapeImportEvictionPlan {
            map: map.clone(),
            drive_serial: drive.into(),
            source: at,
            barcode: barcode.into(),
            home,
            volume,
            pool: placement.pool_id,
        };
        let locations = [management::moves::MoveLocation {
            address: at,
            kind: management::moves::MoveLocationKind::Drive,
            drive_serial: Some(drive.into()),
        }];
        if logical_libraries::pool_library_at(&tr, ns, serial, placement.pool_id).await?
            != import.request().logical_library()
        {
            return Ok(None);
        }
        match async {
            logical_libraries::recheck_eviction(
                &tr,
                serial,
                import.request(),
                &locations[0],
                &plan.barcode,
                plan.home,
            )
            .await?;
            logical_libraries::require_plan_capacity(
                &tr,
                serial,
                import.request(),
                &[&locations[0]],
                Some(home),
            )
            .await
        }
        .await
        {
            Err(error)
                if matches!(
                    error.domain(),
                    CatalogError::Invalid(_) | CatalogError::PoolBusy
                ) =>
            {
                return Ok(None);
            }
            other => other?,
        }
        match require_victim_at(&tr, import, &plan).await {
            Ok(()) => Ok(Some(plan)),
            Err(error)
                if matches!(
                    error.domain(),
                    CatalogError::OwnerFenced | CatalogError::PoolBusy
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn drive_intake_eviction(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
    ) -> Result<Option<DriveIntakeEviction>> {
        let tr = self.db.create_trx()?;
        let Some((import, record, _, abort)) = unload_at(&tr, serial, route, drive, claim).await?
        else {
            return Ok(None);
        };
        let plan = record.plan.eviction.expect("checked by unload_at");
        if abort && record.drive_unload.is_none() {
            return Ok(None);
        }
        let writer = if record.drive_unload.is_none() {
            volume_write_binding::eviction_epoch_at(
                &tr,
                import.request().namespace(),
                &DriveReadOwner {
                    drive: drive.into(),
                    claim,
                    volume: plan.volume,
                },
            )
            .await?
        } else {
            None
        };
        Ok(Some(DriveIntakeEviction {
            operation: import.request().operation(),
            volume: plan.volume,
            writer,
            command: record.drive_unload.map(|unload| unload.command),
            unloaded: record
                .drive_unload
                .is_some_and(|unload| unload.observed == Some(claim)),
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn start_intake_unload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
        operation: Uuid,
        command: Uuid,
        index: Option<ActiveIndexIdentity>,
    ) -> Result<bool> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let Some((import, mut record, owner, abort)) =
                            unload_at(&tr, serial, route, drive, claim).await?
                        else {
                            return Ok(false);
                        };
                        if import.request().operation() != operation {
                            return Ok(false);
                        }
                        if let Some(unload) = record.drive_unload {
                            return Ok(unload.command == command
                                && unload.original == claim
                                && unload.observed.is_none());
                        }
                        if abort || command.is_nil() {
                            return Ok(false);
                        }
                        let volume = record
                            .plan
                            .eviction
                            .as_ref()
                            .expect("original victim")
                            .volume;
                        let ns = import.request().namespace();
                        let exact = DriveReadOwner {
                            drive: drive.into(),
                            claim,
                            volume,
                        };
                        if volume_write_binding::eviction_epoch_at(&tr, ns, &exact)
                            .await?
                            .is_some()
                        {
                            volume_write_binding::require_settled_eviction(
                                &tr,
                                serial,
                                volume,
                                index.ok_or(CatalogError::Incomplete)?,
                            )
                            .await?;
                        } else {
                            node_attempts::require_no_pending_at(&tr, volume).await?;
                            volume_write_binding::require_deferred_release_at(&tr, ns, volume)
                                .await?;
                        }
                        unload::prepare_at(&tr, serial, volume, operation, index).await?;
                        record.drive_unload = Some(DriveUnload {
                            command,
                            original: claim,
                            observed: None,
                        });
                        let encoded = bytes(&record)?;
                        store(
                            &tr,
                            &owner_key(ns, serial, drive),
                            drive_ownership::Record {
                                phase: Phase::Draining { volume },
                                ..owner
                            },
                        )?;
                        tr.set(&key(&import), &encoded);
                        Ok(true)
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn confirm_intake_unload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
        operation: Uuid,
        command: Uuid,
        evidence: UnloadEvidence,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let Some((import, mut record, _, _)) =
                            unload_at(&tr, serial, route, drive, claim).await?
                        else {
                            return Ok(());
                        };
                        let unload = record
                            .drive_unload
                            .as_mut()
                            .filter(|value| {
                                value.command == command
                                    && import.request().operation() == operation
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        if unload.observed.is_none() {
                            let volume = record
                                .plan
                                .eviction
                                .as_ref()
                                .ok_or(CatalogError::Incomplete)?
                                .volume;
                            unload::confirm_at(&tr, volume, operation, evidence).await?;
                        }
                        unload.observed = Some(claim);
                        tr.set(&key(&import), &bytes(&record)?);
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }
}
