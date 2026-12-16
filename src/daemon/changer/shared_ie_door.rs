//! Consume only the original durable permit, then observe the device's door cycle.
use super::*;
use crate::managed_catalog::{DoorDecision, DoorPhase};

// Recheck the same serving round at each lease boundary. Keep the same
// authorization future and the original total budget across renewals.
pub(super) async fn within_permit(
    permit: &Permission,
    round: u64,
    work: impl Future<Output = Result<bool>>,
) -> Result<bool> {
    let end = Instant::now()
        + INVENTORY_RPC_BUDGET
        + 2 * super::super::http::shared_ie_gateway::AUTH_TIMEOUT;
    tokio::pin!(work);
    loop {
        let lease = permit.deadline(round, Phase::Serving).ok_or_else(|| {
            crate::error::TapeError::OwnershipLost {
                device: "机械手".into(),
                detail: "机械手执行许可已失效".into(),
            }
        })?;
        match tokio::time::timeout_at(end.min(lease).into(), &mut work).await {
            Ok(result) => return result,
            Err(_) if Instant::now() >= end => return Err(unavailable("机械手操作回执超时")),
            Err(_) => continue,
        }
    }
}

#[tokio::test]
async fn door_check_survives_same_round_renewal_only() {
    let permit = Permission::default();
    assert!(permit.renew(
        1,
        Phase::Serving,
        Instant::now() + Duration::from_millis(70)
    ));
    let work = async {
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(6)));
        tokio::time::sleep(Duration::from_millis(120)).await;
        Ok(true)
    };
    assert!(within_permit(&permit, 1, work).await.unwrap());
    permit.close(1);
    assert!(within_permit(&permit, 1, async { Ok(true) }).await.is_err());
}

// Detect malformed occupied I/E elements before strict catalog normalization.
// Never turn a duplicate or missing label into an empty slot.
fn station_conflicts(rows: &[ElementStatus]) -> Vec<u16> {
    let mut labels = std::collections::BTreeMap::new();
    for row in rows.iter().filter(|row| row.full) {
        if let Some(tag) = row.volume_tag.as_deref() {
            *labels.entry(tag).or_insert(0usize) += 1;
        }
    }
    rows.iter()
        .filter(|row| {
            row.full
                && row.element_type == ElementType::ImportExport
                && row.volume_tag.as_deref().is_none_or(|tag| {
                    crate::managed_catalog::validate_barcode(tag).is_err()
                        || labels.get(tag) != Some(&1)
                })
        })
        .map(|row| row.address)
        .collect()
}

#[test]
fn door_conflicts_are_isolated_without_changing_inventory_rules() {
    use crate::scsi::sim::{SimCartridge, SimLibrary};
    let library = SimLibrary::new(1, 1, 1);
    library
        .insert_cartridge(SimCartridge::blank("TEST01L8", 1 << 20), 0)
        .unwrap();
    let device = library.changer();
    let mut changer = MediumChanger::new(&device);
    let map = changer.load_address_map().unwrap().clone();
    let mut rows = changer.read_all_status().unwrap();
    assert!(station_conflicts(&rows).is_empty());
    let index = rows
        .iter()
        .position(|row| row.address == map.ie_start)
        .unwrap();
    rows[index].full = true;
    for tag in [None, Some("A/B".to_owned()), Some("TEST01L8".to_owned())] {
        rows[index].volume_tag = tag;
        assert_eq!(station_conflicts(&rows), [map.ie_start]);
    }
    rows[index].volume_tag = Some("OTHER1L8".into());
    assert!(station_conflicts(&rows).is_empty());
}

impl Worker {
    pub(super) async fn poll_ie_door(
        &self,
        active: &mut Active,
        permit: &Permission,
    ) -> Result<bool> {
        let Some(config) = self.shared_ie.as_ref() else {
            return Ok(false);
        };
        let control = &self.control;
        let claim = active.claim;
        let Some(task) = control
            .catalog
            .ie_door_work(control.route, &control.serial, claim)
            .await
            .map_err(catalog)?
        else {
            return Ok(false);
        };
        let device = &active.device;
        let _activity = permit.begin_device_activity(claim.round)?;
        reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
        match task.phase {
            DoorPhase::Pending => {
                let revision = device.ie_door_revision();
                let pickup = task.pickup_identity.zip(task.target_generation).map(
                    |(identity, generation)| crate::scsi::transport::IePickupProof {
                        address: task.target,
                        identity,
                        generation,
                    },
                );
                let pickup_matches = || {
                    task.request.export.is_none()
                        || pickup.is_some_and(|proof| {
                            !proof.identity.is_nil()
                                && device.element_media_identity(task.target)
                                    == Some(proof.identity)
                                && device.ie_slot_generation(task.target) == Some(proof.generation)
                        })
                };
                let mut approved = false;
                let operation = task.request.request_id;
                let mut decision = active
                    .stopped_door
                    .filter(|(id, _)| *id == operation)
                    .map(|(_, reason)| reason);
                if decision.is_none()
                    && revision.is_some()
                    && task.started_by(claim)
                    && device.ie_door_scope().as_ref() == Some(&task.scope.ie_slots)
                {
                    let inventory_revision = device.changer_inventory_revision();
                    let mut changer = MediumChanger::new(device);
                    let map = changer.load_address_map()?.clone();
                    let rows = changer.read_all_status()?;
                    if task.inspect_anomaly && task.request.case.is_some() {
                        approved = task.permits_inspection(device.ie_slot_generation(task.target))
                            && map.shared_ie_addresses().is_some_and(|slots| {
                                slots
                                    .iter()
                                    .copied()
                                    .eq(task.scope.ie_slots.iter().copied())
                            })
                            && rows.iter().any(|row| {
                                row.address == task.target
                                    && row.element_type == ElementType::ImportExport
                                    && Snapshot::enabled(row, true).is_ok()
                                    && row.export_enabled == Some(true)
                            });
                    } else if station_conflicts(&rows).is_empty() {
                        // Reject a conflicting sample before strict normalization.
                        // A Pending request has not received an open permit yet.
                        let sample = crate::daemon::executor::management::build_snapshot(
                            device,
                            &control.serial,
                            &self.drives,
                            claim.node,
                            claim.round,
                            inventory_revision,
                            (map, rows),
                        )?;
                        let target = sample.at(task.target)?;
                        let current = target.volume_tag.as_deref().filter(|_| target.full);
                        approved = Snapshot::enabled(target, true).is_ok()
                            && target.element_type == ElementType::ImportExport
                            && current == task.barcode.as_deref()
                            && if task.request.case.is_some() {
                                target.full == task.barcode.is_some()
                                    && target.export_enabled == Some(true)
                            } else if task.request.export.is_some() {
                                target.export_enabled == Some(true)
                                    && target.is_data_medium()
                                    && pickup_matches()
                            } else {
                                target.import_enabled == Some(true) && !target.full
                            };
                    }
                }
                if approved {
                    let check = async {
                        if !config
                            .authorize_door(task.principal, task.action(), &task.scope)
                            .await?
                        {
                            return Ok(false);
                        }
                        if task.request.case.is_some() {
                            return config
                                .authorize_door(task.principal, "pickup", &task.scope)
                                .await;
                        }
                        Ok(true)
                    };
                    decision = Some(
                        match shared_ie::authorize_or_stop(
                            &mut active.stopped_door,
                            (operation, DoorDecision::Unavailable),
                            check,
                        )
                        .await
                        {
                            Ok(true) => DoorDecision::Approved,
                            Ok(false) => DoorDecision::Revoked,
                            Err(error) => {
                                log::warn!("共享站门 {operation} 授权失败：{error}");
                                DoorDecision::Unavailable
                            }
                        },
                    );
                }
                let mut decision = decision.unwrap_or(DoorDecision::PreconditionsChanged);
                if decision == DoorDecision::Approved
                    && (!pickup_matches() || device.ie_door_revision() != revision)
                {
                    decision = DoorDecision::PreconditionsChanged;
                }
                if decision != DoorDecision::Approved {
                    active.stopped_door = Some((operation, decision));
                }
                reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                if control
                    .catalog
                    .issue_ie_door(control.route, claim, &task, decision, revision)
                    .await
                    .map_err(catalog)?
                {
                    device.open_ie_door(
                        &task.scope.ie_slots,
                        pickup,
                        task.request.request_id,
                        revision.ok_or_else(|| unavailable("缺少获准的门代次"))?,
                        claim.reservation(),
                    )?;
                }
                active.stopped_door = None;
            }
            DoorPhase::Issued => {
                let Some(cycle) = device.ie_door_cycle(task.request.request_id)? else {
                    if let Some(revision) = task.issue_revision
                        && device.revoke_unused_ie_door(
                            task.request.request_id,
                            revision,
                            claim.reservation(),
                        )?
                    {
                        reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                        control
                            .catalog
                            .settle_unused_ie_door(control.route, claim, &task)
                            .await
                            .map_err(catalog)?;
                    }
                    return Ok(true);
                };
                if cycle.open {
                    return Ok(true);
                }
                if device.ie_door_scope().as_ref() != Some(&task.scope.ie_slots) {
                    return Ok(true);
                }
                let inventory_revision = device.changer_inventory_revision();
                let mut changer = MediumChanger::new(device);
                let map = changer.load_address_map()?.clone();
                let rows = changer.read_all_status()?;
                let conflicts = station_conflicts(&rows);
                if !conflicts.is_empty() {
                    if !map.shared_ie_addresses().is_some_and(|slots| {
                        slots
                            .iter()
                            .copied()
                            .eq(task.scope.ie_slots.iter().copied())
                    }) || device.ie_door_cycle(task.request.request_id)?.as_ref() != Some(&cycle)
                    {
                        return Ok(true);
                    }
                    let target = rows
                        .iter()
                        .find(|row| {
                            row.address == task.target
                                && row.element_type == ElementType::ImportExport
                                && (!row.full || row.volume_tag.is_some())
                                && Snapshot::enabled(row, true).is_ok()
                        })
                        .and_then(|row| {
                            device.ie_slot_generation(task.target).map(|generation| {
                                (
                                    generation,
                                    row.volume_tag.as_deref().filter(|_| row.full),
                                    device.element_media_identity(task.target),
                                )
                            })
                        });
                    if inventory_revision.is_none()
                        || device.changer_inventory_revision() != inventory_revision
                        || device.ie_door_cycle(task.request.request_id)?.as_ref() != Some(&cycle)
                    {
                        return Ok(true);
                    }
                    reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                    control
                        .catalog
                        .isolate_closed_door(
                            control.route,
                            claim,
                            &task,
                            &cycle,
                            &conflicts,
                            target,
                        )
                        .await
                        .map_err(catalog)?;
                    active.pending_inventory = None;
                    return Ok(true);
                }
                let sample = crate::daemon::executor::management::build_snapshot(
                    device,
                    &control.serial,
                    &self.drives,
                    claim.node,
                    claim.round,
                    inventory_revision,
                    (map, rows),
                )?;
                let placement = sample
                    .element_placements
                    .as_ref()
                    .and_then(|p| p.slots.get(&task.target).copied());
                if device.ie_door_cycle(task.request.request_id)?.as_ref() != Some(&cycle) {
                    return Ok(true);
                }
                reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                control
                    .catalog
                    .settle_ie_door(
                        control.route,
                        claim,
                        &task,
                        &cycle,
                        &sample.observation,
                        placement,
                        sample.element_placements.as_ref().map(|proof| &proof.slots),
                    )
                    .await
                    .map_err(catalog)?;
            }
            _ => return Err(unavailable("未结清门周期状态无效")),
        }
        Ok(true)
    }
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn malformed_neighbor_refuses_pickup_then_inspection_and_replacement_settle() {
    check_station(Scenario::Complete);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn pickup_dispute_before_issue_refuses_permit() {
    check_station(Scenario::Frozen);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn pickup_dispute_after_open_keeps_reservation() {
    check_station(Scenario::FrozenOpen);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn robot_return_missing_generation_yields_to_export() {
    check_station(Scenario::RobotGap);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn locked_intake_waits_for_missing_proof() {
    check_station(Scenario::IntakeProof);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn intake_deadline_crossed_after_preflight_cannot_issue_move() {
    check_station(Scenario::IntakeCrossed);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn mixed_intake_without_identity_keeps_other_receipt() {
    check_station(Scenario::MixedProof);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER 和 SimLibrary"]
fn expired_locked_intake_cannot_issue_move() {
    check_station(Scenario::IntakeExpired);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn pickup_identity_changed_before_permit_blocks_open() {
    check_station(Scenario::ChangedPickup);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn live_storage_proof_gap_allows_another_batch() {
    check_station(Scenario::MissingLive);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn locked_source_proof_gap_resumes_without_second_move() {
    check_station(Scenario::MissingLocked);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn missing_storage_identity_preserves_original_queue() {
    check_station(Scenario::MissingStorage);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn unused_inspection_permit_preserves_pickup_restoration() {
    check_station(Scenario::UnusedInspection);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn opened_inspection_retires_pickup_restoration() {
    check_station(Scenario::Inspected);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn missing_pickup_identity_preserves_handoff() {
    check_station(Scenario::MissingIdentity);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn conflicting_insert_identity_blocks_replacement() {
    check_station(Scenario::ReplacementConflict);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn conflicting_insert_identity_blocks_deposit() {
    check_station(Scenario::DepositConflict);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn station_waits_for_delayed_acquire_and_release_in_both_directions() {
    check_station(Scenario::Delayed);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn rejected_controlled_moves_settle_and_release() {
    check_station(Scenario::RejectControlled);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn rejected_robot_moves_settle_and_release() {
    check_station(Scenario::RejectRobot);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn controlled_home_conflict_after_arming_releases_gate() {
    check_station(Scenario::ArmedControlledConflict);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn robot_home_conflict_after_arming_releases_gate() {
    check_station(Scenario::ArmedRobotConflict);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn robot_home_conflict_when_history_marks_tape_inside() {
    check_station(Scenario::HistoryInside);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn controlled_home_conflict_does_not_block_later_export() {
    check_station(Scenario::ControlledReturnConflict);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn stored_home_conflict_does_not_block_controlled_return() {
    check_station(Scenario::ControlledStoredConflict);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn stored_home_conflict_does_not_block_robot_return() {
    check_station(Scenario::StoredConflict);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn stored_native_home_conflict_does_not_block_controlled_return() {
    check_station(Scenario::ControlledStoredNativeConflict);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn stored_native_home_conflict_does_not_block_robot_return() {
    check_station(Scenario::StoredNativeConflict);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn robot_home_conflict_does_not_block_later_export() {
    check_station(Scenario::ReturnConflict);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn native_home_conflict_does_not_block_later_return() {
    check_station(Scenario::NativeHomeConflict);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER 和 SimLibrary"]
fn home_conflict_does_not_block_later_return() {
    check_station(Scenario::HomeConflict);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn earlier_export_runs_before_ready_batch_return() {
    check_station(Scenario::BothReady);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn full_station_allows_later_batch_return_to_free_a_slot() {
    check_station(Scenario::Full);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn first_inventory_cannot_replace_missing_close_generation() {
    check_station(Scenario::MissingClose);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER 和 SimLibrary"]
fn later_empty_generation_cannot_settle_original_pickup() {
    check_station(Scenario::ChangedEmptyGeneration);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER 和 SimLibrary"]
fn temporarily_hidden_empty_generation_allows_original_reconciliation() {
    check_station(Scenario::HiddenGeneration);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn missing_empty_generation_preserves_handoff() {
    check_station(Scenario::MissingGeneration);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn missing_export_sample_allows_ready_batch_return() {
    check_station(Scenario::Partial);
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq)]
enum Scenario {
    Complete,
    Inspected,
    UnusedInspection,
    MissingStorage,
    MissingLocked,
    MissingLive,
    ChangedPickup,
    MixedProof,
    IntakeExpired,
    IntakeCrossed,
    IntakeProof,
    RobotGap,
    ReturnConflict,
    ControlledReturnConflict,
    ArmedRobotConflict,
    ArmedControlledConflict,
    HistoryInside,
    FrozenOpen,
    Frozen,
    MissingIdentity,
    MissingGeneration,
    HiddenGeneration,
    ChangedEmptyGeneration,
    MissingClose,
    DepositConflict,
    ReplacementConflict,
    Delayed,
    RejectControlled,
    RejectRobot,
    StoredConflict,
    ControlledStoredConflict,
    StoredNativeConflict,
    ControlledStoredNativeConflict,
    HomeConflict,
    NativeHomeConflict,
    BothReady,
    Full,
    Partial,
}

#[cfg(test)]
fn check_station(fault: Scenario) {
    // Like the gateway scenario, construct and poll the complete simulated
    // worker on one dedicated thread, including in unoptimized test builds.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(station_scenario(fault));
        })
        .unwrap()
        .join()
        .unwrap();
}

#[cfg(test)]
async fn station_scenario(fault: Scenario) {
    use crate::managed_catalog::{DoorRequest, ManagedCatalog, RemovalReconciliation};
    use crate::scsi::sim::{IE_START, SimCartridge, SimLibrary};
    use uuid::Uuid;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    // A conflicting native claim reserves the first storage slot. The
    // independent return needs a genuinely free alternative to be runnable.
    let stored_native = matches!(
        fault,
        Scenario::StoredNativeConflict | Scenario::ControlledStoredNativeConflict
    );
    let storage = if fault == Scenario::NativeHomeConflict || stored_native {
        3
    } else {
        2
    };
    let return_conflict = matches!(
        fault,
        Scenario::ControlledReturnConflict
            | Scenario::ReturnConflict
            | Scenario::ArmedControlledConflict
            | Scenario::ArmedRobotConflict
            | Scenario::HistoryInside
    );
    let robot_only = matches!(
        fault,
        Scenario::ReturnConflict
            | Scenario::ArmedRobotConflict
            | Scenario::HistoryInside
            | Scenario::RobotGap
            | Scenario::RejectRobot
            | Scenario::StoredConflict
            | Scenario::StoredNativeConflict
    );
    let sim = SimLibrary::new(1, storage, 2);
    let operator = Uuid::new_v4();
    let export = Uuid::new_v4();
    let (serial, domain, route, claim) = catalog
        .two_slot_pickup_fixture(&sim, operator, export, robot_only)
        .await;
    let permit = Arc::new(Permission::default());
    assert!(permit.renew(
        claim.round,
        Phase::Serving,
        Instant::now() + Duration::from_secs(60)
    ));
    let paired = matches!(
        fault,
        Scenario::Full
            | Scenario::Delayed
            | Scenario::RejectControlled
            | Scenario::RejectRobot
            | Scenario::StoredConflict
            | Scenario::StoredNativeConflict
            | Scenario::ControlledStoredConflict
            | Scenario::ControlledStoredNativeConflict
            | Scenario::NativeHomeConflict
            | Scenario::HomeConflict
            | Scenario::BothReady
            | Scenario::Partial
            | Scenario::MissingStorage
            | Scenario::MissingLocked
            | Scenario::MissingLive
            | Scenario::RobotGap
            | Scenario::MixedProof
            | Scenario::IntakeProof
            | Scenario::IntakeExpired
            | Scenario::IntakeCrossed
    ) || return_conflict;
    if paired {
        sim.insert_cartridge(SimCartridge::blank("NEXT01L8", 1 << 20), 1)
            .unwrap();
        if matches!(
            fault,
            Scenario::Full
                | Scenario::IntakeProof
                | Scenario::IntakeExpired
                | Scenario::IntakeCrossed
        ) {
            sim.set_ie_station_open(true).unwrap();
            sim.insert_into_ie(SimCartridge::blank("EXTRA1L8", 1 << 20), 1)
                .unwrap();
            sim.set_ie_station_open(false).unwrap();
        }
    }
    let mut dev = sim.changer_as(u32::from(claim.node));
    let command_log = Arc::new(std::sync::Mutex::new(Vec::new()));
    dev.share_command_log(command_log.clone());
    let drives = vec!["SIMDRV0000".to_owned()];
    let sample = crate::daemon::executor::management::capture_changer(
        &dev,
        &serial,
        &drives,
        claim.node,
        claim.round,
    )
    .unwrap();
    catalog
        .record_changer_inventory_sample(
            &serial,
            route,
            claim,
            &sample.observation,
            sample.element_placements.as_ref().map(|p| &p.slots),
        )
        .await
        .unwrap();
    let mut active = Active::new(
        claim,
        None,
        GuardedTransport::new(Box::new(dev), permit.clone(), claim.round),
    );
    let worker = Worker {
        control: DeviceCatalog {
            catalog: catalog.clone(),
            serial: serial.clone(),
            route,
            storage: Default::default(),
        },
        drives,
        node: claim.node,
        events: mpsc::channel().0,
        writable: true,
        shared_ie: Some(SharedIeGatewayConfig::test_admin(domain, operator)),
    };
    if paired {
        use crate::managed_catalog::PrepareMoveBatch;
        let routes = std::collections::BTreeMap::from([(serial.clone(), route)]);
        if matches!(
            fault,
            Scenario::StoredConflict
                | Scenario::StoredNativeConflict
                | Scenario::ControlledStoredConflict
                | Scenario::ControlledStoredNativeConflict
        ) {
            catalog
                .stored_conflict_fixture(&serial, stored_native)
                .await;
            if stored_native {
                let storage_identity = async |visible: bool| {
                    sim.hide_identity(
                        (!visible).then_some((crate::scsi::sim::STORAGE_START + 1, false)),
                    );
                    let sample = crate::daemon::executor::management::capture_changer(
                        &sim.changer_as(u32::from(claim.node)),
                        &serial,
                        &worker.drives,
                        claim.node,
                        claim.round,
                    )
                    .unwrap();
                    catalog
                        .record_changer_inventory_sample(
                            &serial,
                            route,
                            claim,
                            &sample.observation,
                            sample.element_placements.as_ref().map(|p| &p.slots),
                        )
                        .await
                        .unwrap();
                };
                for (reverse, foreign, reason, late, forward) in [
                    (Some("NEXT01L8"), true, "home_conflict", false, true),
                    (Some("NEXT01L8"), false, "home_unverified", false, true),
                    (Some("OTHER1L8"), false, "home_conflict", false, true),
                    (None, false, "home_unverified", false, true),
                    (None, true, "home_conflict", false, true),
                    (None, false, "home_unverified", true, true),
                    (Some("NEXT01L8"), true, "home_conflict", true, true),
                    (Some("OTHER1L8"), false, "home_conflict", false, false),
                ] {
                    if late {
                        catalog
                            .stored_evidence_fixture(&serial, Some("NEXT01L8"), false, true)
                            .await;
                    } else {
                        catalog
                            .stored_evidence_fixture(&serial, reverse, foreign, forward)
                            .await;
                    }
                    let hide_uuid = !robot_only && !late && forward && reverse == Some("NEXT01L8");
                    if robot_only && !late && reverse == Some("NEXT01L8") && !foreign {
                        continue;
                    }
                    if hide_uuid {
                        storage_identity(false).await;
                    }
                    let request = PrepareMoveBatch {
                        management_domain: domain,
                        request_id: Uuid::new_v4(),
                        barcodes: vec!["NEXT01L8".into()],
                        location: "homeslot".into(),
                        library: Some(serial.clone()),
                        pool: None,
                    };
                    let preview = catalog
                        .preview_move_batch(&routes, operator, &request)
                        .await
                        .unwrap();
                    let prepared = catalog
                        .prepare_move_batch(
                            &routes,
                            operator,
                            &request,
                            &preview,
                            &Default::default(),
                        )
                        .await
                        .unwrap();
                    let preview = catalog
                        .preview_prepared_move_batch(operator, &request)
                        .await
                        .unwrap();
                    let proofs = serde_json::from_value(prepared["source_proofs"].clone()).unwrap();
                    if late {
                        assert_eq!(prepared["items"][0]["state"], "prepared", "{prepared}");
                        catalog
                            .stored_evidence_fixture(&serial, reverse, foreign, forward)
                            .await;
                    } else {
                        assert_eq!(prepared["items"][0]["state"], "rejected", "{prepared}");
                        assert_eq!(prepared["items"][0]["reason"], reason, "{prepared}");
                    }
                    let (submitted, _) = catalog
                        .submit_move_batch(&routes, operator, &request, &preview, &proofs)
                        .await
                        .unwrap();
                    assert_eq!(submitted["items"][0]["state"], "rejected", "{submitted}");
                    assert_eq!(submitted["items"][0]["reason"], reason, "{submitted}");
                    if hide_uuid {
                        storage_identity(true).await;
                    }
                }
                catalog.stored_conflict_fixture(&serial, true).await;
                catalog
                    .conflict_export_home_fixture(
                        &serial,
                        crate::scsi::sim::STORAGE_START + 1,
                        Some(route.route.namespace),
                    )
                    .await;
            }
            let request = PrepareMoveBatch {
                management_domain: domain,
                request_id: Uuid::new_v4(),
                barcodes: vec!["NEXT01L8".into(), "TAKE01L8".into()],
                location: "homeslot".into(),
                library: Some(serial.clone()),
                pool: None,
            };
            let preview = catalog
                .preview_move_batch(&routes, operator, &request)
                .await
                .unwrap();
            let prepared = catalog
                .prepare_move_batch(&routes, operator, &request, &preview, &Default::default())
                .await
                .unwrap();
            assert_eq!(prepared["items"][0]["state"], "rejected", "{prepared}");
            assert_eq!(prepared["items"][0]["reason"], "home_conflict");
            assert_eq!(prepared["items"][1]["state"], "prepared");
            let preview = catalog
                .preview_prepared_move_batch(operator, &request)
                .await
                .unwrap();
            let proofs = serde_json::from_value(prepared["source_proofs"].clone()).unwrap();
            let (batch, _) = catalog
                .submit_move_batch(&routes, operator, &request, &preview, &proofs)
                .await
                .unwrap();
            let id = batch["batch_id"]
                .as_str()
                .unwrap()
                .strip_prefix("batch-")
                .unwrap()
                .parse()
                .unwrap();
            for _ in 0..16 {
                active.shared_export_due = Instant::now();
                active.inventory_due = Instant::now();
                Box::pin(worker.tick(&mut active, &permit)).await.unwrap();
                let result = catalog
                    .get_move_batch(domain, operator, id, None)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(result["items"][0]["reason"], "home_conflict", "{result}");
                if result["items"][1]["state"] == "succeeded" {
                    return;
                }
            }
            panic!("有效收回项未结清");
        }
        if fault == Scenario::MixedProof {
            let request = PrepareMoveBatch {
                management_domain: domain,
                request_id: Uuid::new_v4(),
                barcodes: vec!["TAKE01L8".into(), "NEXT01L8".into()],
                location: "ieslot".into(),
                library: Some(serial.clone()),
                pool: None,
            };
            let preview = catalog
                .preview_move_batch(&routes, operator, &request)
                .await
                .unwrap();
            let prepared = catalog
                .prepare_move_batch(&routes, operator, &request, &preview, &Default::default())
                .await
                .unwrap();
            for row in prepared["items"].as_array().unwrap() {
                assert_eq!(row["state"], "prepared", "{prepared}");
            }
            let proofs = serde_json::from_value(prepared["source_proofs"].clone()).unwrap();
            let preview = catalog
                .preview_prepared_move_batch(operator, &request)
                .await
                .unwrap();
            sim.hide_identity(Some((IE_START, false)));
            let sample = crate::daemon::executor::management::capture_changer(
                &sim.changer_as(u32::from(claim.node)),
                &serial,
                &worker.drives,
                claim.node,
                claim.round,
            )
            .unwrap();
            catalog
                .record_changer_inventory_sample(
                    &serial,
                    route,
                    claim,
                    &sample.observation,
                    sample.element_placements.as_ref().map(|p| &p.slots),
                )
                .await
                .unwrap();
            for _ in 0..2 {
                let (batch, _) = catalog
                    .submit_move_batch(&routes, operator, &request, &preview, &proofs)
                    .await
                    .unwrap();
                assert_eq!(
                    batch["items"][0]["reason"], "original_handoff_unavailable",
                    "{batch}"
                );
                assert_eq!(batch["items"][1]["state"], "waiting_resource", "{batch}");
            }
            return;
        }
        let submit = async |barcode: &str, location: &str| {
            let request = PrepareMoveBatch {
                management_domain: domain,
                request_id: Uuid::new_v4(),
                barcodes: vec![barcode.into()],
                location: location.into(),
                library: Some(serial.clone()),
                pool: None,
            };
            let preview = catalog
                .preview_move_batch(&routes, operator, &request)
                .await
                .unwrap();
            let prepared = catalog
                .prepare_move_batch(&routes, operator, &request, &preview, &Default::default())
                .await
                .unwrap();
            let preview = catalog
                .preview_prepared_move_batch(operator, &request)
                .await
                .unwrap();
            let proofs = serde_json::from_value(prepared["source_proofs"].clone()).unwrap();
            let (batch, _) = catalog
                .submit_move_batch(&routes, operator, &request, &preview, &proofs)
                .await
                .unwrap();
            assert_eq!(batch["items"][0]["state"], "waiting_resource", "{batch}");
            batch["batch_id"]
                .as_str()
                .unwrap()
                .strip_prefix("batch-")
                .unwrap()
                .parse::<Uuid>()
                .unwrap()
        };
        let (export, intake) = if return_conflict || fault == Scenario::RobotGap {
            let intake = submit("TAKE01L8", "homeslot").await;
            (submit("NEXT01L8", "ieslot").await, intake)
        } else {
            (
                submit("NEXT01L8", "ieslot").await,
                submit("TAKE01L8", "homeslot").await,
            )
        };
        let item = async |batch| {
            catalog
                .get_move_batch(domain, operator, batch, None)
                .await
                .unwrap()
                .unwrap()["items"][0]
                .clone()
        };
        if matches!(
            fault,
            Scenario::Delayed
                | Scenario::NativeHomeConflict
                | Scenario::HomeConflict
                | Scenario::RejectControlled
                | Scenario::RejectRobot
        ) {
            let original_identity = active.device.element_media_identity(IE_START).unwrap();
            let delayed = fault == Scenario::Delayed;
            let conflict = matches!(fault, Scenario::HomeConflict | Scenario::NativeHomeConflict);
            if delayed {
                sim.delay_station();
            } else if conflict {
                catalog
                    .conflict_export_home_fixture(
                        &serial,
                        crate::scsi::sim::STORAGE_START + 1,
                        (fault == Scenario::NativeHomeConflict).then_some(route.route.namespace),
                    )
                    .await;
            } else {
                sim.reject_moves(true);
            }
            let tick = async |a: &mut Active| {
                a.shared_export_due = Instant::now();
                a.inventory_due = Instant::now();
                a.intake_retry = Instant::now();
                Box::pin(worker.tick(a, &permit)).await
            };
            let mut completions = vec![];
            let mut checked_rejection = false;
            if delayed {
                sim.set_inventory_fault(Some(
                    crate::scsi::sim::InventoryFault::ChangerPrUnavailable,
                ));
                assert!(tick(&mut active).await.is_err());
                sim.set_inventory_fault(None);
            }
            for _ in 0..32 {
                if let Err(err) = tick(&mut active).await {
                    if delayed {
                        assert!(err.to_string().contains("模拟站锁命令延迟"), "{err}");
                        for _ in 0..2 {
                            tick(&mut active).await.unwrap();
                        }
                        completions.push(sim.complete_station());
                    } else {
                        assert!(
                            matches!(
                                err,
                                crate::error::TapeError::ScsiCommand { sense_key: 5, .. }
                            ),
                            "{err}"
                        );
                        let (batch, slot) = if checked_rejection {
                            (intake, 0)
                        } else {
                            (export, 1)
                        };
                        let pending = item(batch).await;
                        assert_eq!(pending["state"], "outcome_unconfirmed", "{pending}");
                        assert_eq!(pending["reason"], "device_rejected", "{pending}");
                        let view = catalog
                            .shared_ie_physical_view(&serial, route, domain)
                            .await
                            .unwrap();
                        let held = &view["slots"][slot]["reservation"];
                        assert_eq!(held["state"], "outcome_unconfirmed", "{held}");
                        assert_eq!(held["reason"], "device_rejected", "{held}");
                        assert!(held["command"].is_string(), "{held}");
                        let pending_command = pending
                            .get("command")
                            .unwrap_or(&pending["execution"]["command"]);
                        assert_eq!(*pending_command, held["command"]);
                        if !checked_rejection {
                            let crate::managed_catalog::ExportWork::Pending(gate) = catalog
                                .shared_export_work(&serial, route, claim, domain)
                                .await
                                .unwrap()
                            else {
                                panic!("原出库应等待核对")
                            };
                            let crate::managed_catalog::DispatchPhase::DeviceRejected { command } =
                                gate.phase
                            else {
                                panic!("拒绝回执缺失")
                            };
                            let identity = active
                                .device
                                .element_media_identity(gate.binding.plan.source.address)
                                .unwrap();
                            let review = async |action: &str, expected: serde_json::Value| {
                                let req=serde_json::from_value(serde_json::json!({"request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"barcode":"NEXT01L8","media_identity":identity,"action":action,"expected_revision":expected})).unwrap();
                                catalog
                                    .review_ie_history(&serial, route, domain, operator, &req)
                                    .await
                                    .unwrap()["revision"]
                                    .clone()
                            };
                            let disputed = review("dispute", serde_json::Value::Null).await;
                            let revision = review("confirm", disputed).await;
                            assert!(tick(&mut active).await.is_err());
                            for outcome in ["export_not_issued", "export_device_rejected"] {
                                let req=serde_json::from_value(serde_json::json!({"request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"barcode":"NEXT01L8","media_identity":identity,"original_generation":gate.name(),"command":command,"outcome":outcome,"expected_revision":revision})).unwrap();
                                let verified = catalog
                                    .verify_export_position(domain, operator, &serial, route, &req)
                                    .await;
                                assert_eq!(
                                    verified.is_ok(),
                                    outcome == "export_device_rejected",
                                    "{verified:?}"
                                );
                            }
                            if !robot_only {
                                tick(&mut active).await.unwrap();
                                let view = catalog
                                    .shared_ie_physical_view(&serial, route, domain)
                                    .await
                                    .unwrap();
                                let slot = &view["slots"][1];
                                assert!(slot["reservation"].is_null(), "{view}");
                                assert_eq!(
                                    slot["cleanup"]["operation"],
                                    serde_json::json!(gate.name())
                                );
                                for row in [&item(export).await, &slot["cleanup"]] {
                                    assert_eq!(row["state"], "unlocking", "{row}");
                                    assert_eq!(row["reason"], "device_rejected", "{row}");
                                }
                            }
                            checked_rejection = true;
                        } else if !robot_only {
                            tick(&mut active).await.unwrap();
                            let view = catalog
                                .shared_ie_physical_view(&serial, route, domain)
                                .await
                                .unwrap();
                            let slot = &view["slots"][0];
                            let row = item(intake).await;
                            assert_eq!(
                                slot["reservation"]["operation"], row["handoff_generation"],
                                "{view}"
                            );
                            assert_eq!(
                                slot["cleanup"]["operation"], row["item_id"],
                                "{slot} {row}"
                            );
                            for entry in [&row, &slot["cleanup"], &slot["reservation"]] {
                                assert_eq!(entry["state"], "unlocking", "{entry}");
                                assert_eq!(entry["reason"], "device_rejected", "{entry}");
                            }
                        }
                    }
                }
                if matches!(
                    item(intake).await["state"].as_str(),
                    Some("succeeded" | "rejected")
                ) {
                    break;
                }
            }
            let out = item(export).await;
            let back = item(intake).await;
            if delayed {
                assert_eq!(completions, [false, true, false, true]);
                assert_eq!(out["state"], "succeeded", "{out}");
                assert_eq!(back["state"], "succeeded", "{back}");
            } else if conflict {
                assert_eq!(out["reason"], "home_conflict", "{out}");
                assert_eq!(back["state"], "succeeded", "{back}");
                if fault == Scenario::NativeHomeConflict {
                    let first = crate::scsi::sim::STORAGE_START;
                    assert_eq!(active.device.element_media_identity(first), None);
                    assert_eq!(
                        active.device.element_media_identity(first + 2),
                        Some(original_identity)
                    );
                }
            } else {
                assert!(checked_rejection);
                for receipt in [&out, &back] {
                    assert_eq!(receipt["state"], "rejected", "{out} {back}");
                    assert_eq!(receipt["reason"], "device_rejected");
                }
                let view = catalog
                    .shared_ie_physical_view(&serial, route, domain)
                    .await
                    .unwrap();
                assert!(view["slots"][1]["reservation"].is_null(), "{view}");
                assert_eq!(
                    view["slots"][0]["reservation"]["operation"],
                    back["handoff_generation"]
                );
                assert!(view["slots"][0]["cleanup"].is_null(), "{view}");
                sim.reject_moves(false);
                let retry = submit("TAKE01L8", "homeslot").await;
                for _ in 0..12 {
                    tick(&mut active).await.unwrap();
                    if item(retry).await["state"] == "succeeded" {
                        break;
                    }
                }
                assert_eq!(
                    item(retry).await["state"],
                    "succeeded",
                    "{}",
                    item(retry).await
                );
            }
            assert!(!sim.managed_station_locked());
            return;
        }
        if return_conflict {
            if matches!(
                fault,
                Scenario::ArmedControlledConflict | Scenario::ArmedRobotConflict
            ) {
                catalog
                    .arm_return_fixture(&serial, route, claim, domain)
                    .await;
                assert_eq!(item(intake).await["state"], "dispatching");
            }
            catalog
                .conflict_return_owner_fixture(
                    &serial,
                    "TAKE01L8",
                    fault == Scenario::HistoryInside,
                )
                .await;
            for _ in 0..16 {
                active.shared_export_due = Instant::now();
                active.inventory_due = Instant::now();
                Box::pin(worker.tick(&mut active, &permit)).await.unwrap();
                if item(export).await["state"] == "succeeded" {
                    break;
                }
            }
            let rejected = item(intake).await;
            assert_eq!(rejected["state"], "rejected", "{rejected}");
            assert_eq!(rejected["reason"], "home_conflict");
            assert_eq!(item(export).await["state"], "succeeded");
            let view = catalog
                .shared_ie_physical_view(&serial, route, domain)
                .await
                .unwrap();
            assert_eq!(
                view["slots"][0]["reservation"]["state"],
                if robot_only {
                    "at_ie"
                } else {
                    "awaiting_pickup"
                },
                "{view}"
            );
            assert_eq!(view["slots"][0]["reservation"]["barcode"], "TAKE01L8");
            assert!(!sim.managed_station_locked());
            assert_eq!(
                command_log
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|&&op| op == crate::scsi::cdb::opcode::MOVE_MEDIUM)
                    .count(),
                1
            );
            let req = PrepareMoveBatch {
                management_domain: domain,
                request_id: Uuid::new_v4(),
                barcodes: vec!["TAKE01L8".into()],
                library: Some(serial.clone()),
                location: "homeslot".into(),
                pool: None,
            };
            let preview = catalog
                .preview_move_batch(&routes, operator, &req)
                .await
                .unwrap();
            let prepared = catalog
                .prepare_move_batch(&routes, operator, &req, &preview, &Default::default())
                .await
                .unwrap();
            let denied = &prepared["items"][0];
            assert_eq!(denied["reason"], "home_conflict", "{denied}");
            assert_eq!(
                denied.get("pool"),
                Some(&serde_json::Value::Null),
                "{denied}"
            );
            return;
        }
        if fault == Scenario::RobotGap {
            sim.hide_ie_generation(Some(IE_START));
            for _ in 0..3 {
                active.shared_export_due = Instant::now();
                Box::pin(worker.tick(&mut active, &permit)).await.unwrap();
            }
            assert_eq!(item(intake).await["state"], "waiting_resource");
            assert_ne!(item(export).await["state"], "waiting_resource");
            sim.hide_ie_generation(None);
            for _ in 0..20 {
                active.shared_export_due = Instant::now();
                active.inventory_due = Instant::now();
                Box::pin(worker.tick(&mut active, &permit)).await.unwrap();
                if item(intake).await["state"] == "succeeded" {
                    break;
                }
            }
            for id in [export, intake] {
                assert_eq!(item(id).await["state"], "succeeded", "{}", item(id).await);
            }
            return;
        }
        let mut before = [item(export).await, item(intake).await];
        let crate::managed_catalog::ExportWork::Waiting(jobs) = catalog
            .shared_export_work(&serial, route, claim, domain)
            .await
            .unwrap()
        else {
            panic!()
        };
        let crate::managed_catalog::QueuedMove::Intake { order, operation } = jobs[1] else {
            panic!()
        };
        let stale = crate::managed_catalog::DeviceClaim {
            round: claim.round - 1,
            ..claim
        };
        assert!(
            catalog
                .try_arm_queued_return(route, &serial, stale, order, operation)
                .await
                .is_err()
        );
        catalog
            .invalidate_shared_sample_fixture(route.route.namespace, &serial)
            .await;
        Box::pin(worker.tick(&mut active, &permit)).await.unwrap();
        for item in &mut before {
            item["reason"] = serde_json::json!("source_unavailable");
        }
        assert_eq!([item(export).await, item(intake).await], before);
        let mut refresh = crate::daemon::executor::management::capture_changer(
            &active.device,
            &serial,
            &worker.drives,
            claim.node,
            claim.round,
        )
        .unwrap();
        if fault == Scenario::MissingStorage {
            refresh.observation["volumes"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|row| row["barcode"] == "NEXT01L8")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove("media_identity")
                .unwrap();
        }
        if fault == Scenario::Partial {
            refresh
                .element_placements
                .as_mut()
                .unwrap()
                .slots
                .remove(&(crate::scsi::sim::STORAGE_START + 1));
        }
        catalog
            .record_changer_inventory_sample(
                &serial,
                route,
                claim,
                &refresh.observation,
                refresh.element_placements.as_ref().map(|p| &p.slots),
            )
            .await
            .unwrap();
        if matches!(fault, Scenario::MissingLive | Scenario::MissingLocked) {
            sim.hide_identity(Some((
                crate::scsi::sim::STORAGE_START + 1,
                fault == Scenario::MissingLocked,
            )));
        }
        active.shared_export_due = Instant::now();
        Box::pin(worker.tick(&mut active, &permit)).await.unwrap();
        sim.hide_identity(None);
        if fault == Scenario::MissingLocked {
            assert_eq!(item(export).await["state"], "dispatching");
            catalog
                .invalidate_shared_sample_fixture(route.route.namespace, &serial)
                .await;
            active.shared_export_due = Instant::now();
            Box::pin(worker.tick(&mut active, &permit)).await.unwrap();
            assert_eq!(item(export).await["state"], "dispatching");
            active.shared_export_due = Instant::now();
            Box::pin(worker.tick(&mut active, &permit)).await.unwrap();
        }
        let (first, second) = if !matches!(fault, Scenario::BothReady | Scenario::MissingLocked) {
            (intake, export)
        } else {
            (export, intake)
        };
        let view = item(first).await;
        assert_eq!(
            view["state"],
            if first == export {
                "outcome_unconfirmed"
            } else {
                "dispatching"
            },
            "{view}"
        );
        assert_eq!(item(second).await["state"], "waiting_resource");
        if fault == Scenario::MissingStorage {
            assert_eq!(item(export).await["reason"], "source_unavailable");
        }
        let before_moves = command_log
            .lock()
            .unwrap()
            .iter()
            .filter(|c| **c == crate::scsi::cdb::opcode::MOVE_MEDIUM)
            .count();
        if matches!(
            fault,
            Scenario::IntakeProof | Scenario::IntakeExpired | Scenario::IntakeCrossed
        ) {
            let advance = async |active: &mut Active| {
                active.shared_export_due = Instant::now();
                Box::pin(worker.tick(active, &permit)).await.unwrap();
            };
            let moves = || {
                command_log
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|c| **c == crate::scsi::cdb::opcode::MOVE_MEDIUM)
                    .count()
            };
            let count = moves();
            advance(&mut active).await;
            if fault == Scenario::IntakeProof {
                sim.hide_identity(Some((IE_START, false)));
                advance(&mut active).await;
                assert_eq!(item(intake).await["state"], "dispatching");
                assert_eq!(moves(), count);
                sim.hide_identity(None);
                sim.hide_ie_generation(Some(IE_START));
                advance(&mut active).await;
                assert_eq!(item(intake).await["state"], "dispatching");
                assert_eq!(moves(), count);
                sim.hide_ie_generation(None);
                catalog
                    .invalidate_shared_sample_fixture(route.route.namespace, &serial)
                    .await;
                advance(&mut active).await;
                assert_eq!(item(intake).await["state"], "dispatching");
                assert_eq!(moves(), count);
            } else {
                if fault == Scenario::IntakeCrossed {
                    let task = catalog
                        .ie_intake_work(route, &serial, claim)
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(!catalog.intake_deadline_passed(&task).await.unwrap());
                    let sample = crate::managed_catalog::SharedIeObservation::capture(
                        &active.device,
                        task.plan.source.address,
                        task.plan.destination.address,
                    )
                    .unwrap();
                    catalog.expire_batch_fixture(domain, operator, intake).await;
                    assert!(
                        !Box::pin(catalog.begin_ie_intake_move(
                            route,
                            claim,
                            &task,
                            &sample,
                            Uuid::new_v4()
                        ))
                        .await
                        .unwrap()
                    );
                } else {
                    catalog.expire_batch_fixture(domain, operator, intake).await;
                    catalog
                        .cancel_move_batch(domain, operator, intake, None)
                        .await
                        .unwrap()
                        .unwrap();
                }
                for _ in 0..4 {
                    advance(&mut active).await;
                    if item(intake).await["state"] == "rejected" {
                        break;
                    }
                }
                let expired = item(intake).await;
                assert_eq!(expired["state"], "rejected", "{expired}");
                assert_eq!(expired["reason"], "queue_deadline_exceeded");
                let child = serde_json::from_value(expired["item_id"].clone()).unwrap();
                assert!(matches!(
                    active.device.ie_lock_state(IE_START, child).unwrap(),
                    crate::scsi::transport::IeLockState::Released(_)
                ));
                let view = catalog
                    .shared_ie_physical_view(&serial, route, domain)
                    .await
                    .unwrap();
                assert_eq!(
                    view["slots"][0]["reservation"]["operation"],
                    expired["handoff_generation"]
                );
                assert_eq!(view["slots"][0]["reservation"]["state"], "awaiting_pickup");
                assert_eq!(moves(), count);
                assert!(active.device.element_media_identity(IE_START).is_some());
                return;
            }
        }
        for _ in 0..20 {
            active.shared_export_due = Instant::now();
            active.inventory_due = Instant::now();
            Box::pin(worker.tick(&mut active, &permit)).await.unwrap();
            if item(second).await["state"] == "succeeded" {
                break;
            }
        }
        if fault == Scenario::IntakeProof {
            assert_eq!(
                command_log
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|c| **c == crate::scsi::cdb::opcode::MOVE_MEDIUM)
                    .count(),
                before_moves + 2
            );
        }
        for id in [export, intake] {
            let view = item(id).await;
            assert_eq!(view["state"], "succeeded", "{view}");
            assert!(view["reason"].is_null(), "{view}");
        }
        return;
    }
    let request = async |export: Option<Uuid>, case: Option<Uuid>| {
        let request_id = Uuid::new_v4();
        let task = catalog
            .door_request_preview(
                domain,
                &serial,
                route,
                operator,
                &DoorRequest {
                    request_id,
                    export,
                    case,
                    handoff_generation: export,
                },
            )
            .await
            .unwrap();
        catalog.request_ie_door(route, &task).await.unwrap();
        request_id
    };
    let status = async |id| {
        catalog
            .ie_door_status(domain, &serial, route, operator, id)
            .await
            .unwrap()
            .unwrap()
            .receipt()
    };
    let view = async || {
        catalog
            .shared_ie_physical_view(&serial, route, domain)
            .await
            .unwrap()
    };
    if matches!(fault, Scenario::Frozen | Scenario::FrozenOpen) {
        let id = request(Some(export), None).await;
        let identity = active.device.element_media_identity(IE_START).unwrap();
        if fault == Scenario::FrozenOpen {
            assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
        }
        let review = serde_json::from_value(serde_json::json!({
            "request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"barcode":"TAKE01L8",
            "media_identity":identity,"action":"dispute"
        }))
        .unwrap();
        let disputed = catalog
            .review_ie_history(&serial, route, domain, operator, &review)
            .await
            .unwrap();
        if fault == Scenario::FrozenOpen {
            sim.remove_from_ie(0).unwrap();
            sim.set_ie_station_open(false).unwrap();
        }
        assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
        if fault == Scenario::Frozen {
            assert!(active.device.ie_door_cycle(id).unwrap().is_none());
            assert_eq!(status(id).await["result"], "door_preconditions_not_met");
        } else {
            assert_eq!(status(id).await["result"], "removed_pending_verification");
            assert!(view().await["slots"][0]["case_id"].is_string());
        }
        assert_eq!(
            view().await["slots"][0]["reservation"]["operation"],
            serde_json::json!(export)
        );
        if fault == Scenario::FrozenOpen {
            let settle = RemovalReconciliation {
                request_id: Uuid::new_v4(),
                case_id: serde_json::from_value(view().await["slots"][0]["case_id"].clone())
                    .unwrap(),
                address: IE_START,
                original_generation: export,
                removal_id: id,
            };
            assert!(
                catalog
                    .reconcile_ie_removal(domain, &serial, route, operator, &settle)
                    .await
                    .is_err()
            );
            let confirm = serde_json::from_value(serde_json::json!({
                "request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"barcode":"TAKE01L8",
                "media_identity":identity,"action":"confirm","expected_revision":disputed["revision"]
            })).unwrap();
            catalog
                .review_ie_history(&serial, route, domain, operator, &confirm)
                .await
                .unwrap();
            let receipt = catalog
                .reconcile_ie_removal(domain, &serial, route, operator, &settle)
                .await
                .unwrap();
            assert_eq!(receipt["status"], "picked_up");
            assert!(view().await["slots"][0]["reservation"].is_null());
        }
        return;
    }
    if fault == Scenario::ChangedPickup {
        let id = request(Some(export), None).await;
        assert!(sim.with_cartridge_mut("TAKE01L8", |t| *t =
            SimCartridge::blank("TAKE01L8", 1 << 20)));
        assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
        assert!(active.device.ie_door_cycle(id).unwrap().is_none());
        assert_eq!(status(id).await["result"], "door_preconditions_not_met");
        assert_eq!(
            view().await["slots"][0]["reservation"]["operation"],
            serde_json::json!(export)
        );
        return;
    }
    let since = view().await["slots"][0]["reservation"]["awaiting_pickup_since_millis"].clone();
    let deposit = request(None, None).await;
    assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
    if matches!(fault, Scenario::Inspected | Scenario::UnusedInspection) {
        sim.lose_door_events();
        sim.set_ie_station_open(false).unwrap();
        assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
        let case = serde_json::from_value(view().await["slots"][0]["case_id"].clone()).unwrap();
        let inspect = request(None, Some(case)).await;
        if fault == Scenario::UnusedInspection {
            let pending = catalog
                .ie_door_work(route, &serial, claim)
                .await
                .unwrap()
                .unwrap();
            assert!(
                catalog
                    .issue_ie_door(
                        route,
                        claim,
                        &pending,
                        DoorDecision::Approved,
                        active.device.ie_door_revision()
                    )
                    .await
                    .unwrap()
            );
            assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
            assert_eq!(status(inspect).await["result"], "door_not_opened");
            let fresh = crate::daemon::executor::management::capture_changer(
                &active.device,
                &serial,
                &worker.drives,
                claim.node,
                claim.round,
            )
            .unwrap();
            catalog
                .record_changer_inventory_sample(
                    &serial,
                    route,
                    claim,
                    &fresh.observation,
                    fresh.element_placements.as_ref().map(|p| &p.slots),
                )
                .await
                .unwrap();
            let restore = crate::managed_catalog::RestorePickupReconciliation {
                request_id: Uuid::new_v4(),
                original_generation: export,
            };
            let restored = catalog
                .restore_ie_pickup(domain, &serial, route, operator, case, &restore)
                .await
                .unwrap();
            assert_eq!(restored["status"], "awaiting_pickup");
            assert!(since.is_i64());
            assert_eq!(
                view().await["slots"][0]["reservation"]["awaiting_pickup_since_millis"],
                since
            );
            return;
        }
        assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
        assert!(active.device.ie_door_cycle(inspect).unwrap().unwrap().open);
        sim.set_ie_station_open(false).unwrap();
        assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
        assert_eq!(status(inspect).await["result"], "unchanged");
        let restore = crate::managed_catalog::RestorePickupReconciliation {
            request_id: Uuid::new_v4(),
            original_generation: export,
        };
        assert!(
            catalog
                .restore_ie_pickup(domain, &serial, route, operator, case, &restore)
                .await
                .is_err()
        );
        assert_eq!(
            view().await["slots"][0]["reservation"]["state"],
            "needs_reconciliation"
        );
        return;
    }
    if fault == Scenario::DepositConflict {
        sim.insert_into_ie(SimCartridge::blank("VALID2L8", 1 << 20), 1)
            .unwrap();
        sim.change_last_event_identity(Some(Uuid::new_v4()));
        sim.set_ie_station_open(false).unwrap();
        assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
        let slot = &view().await["slots"][1];
        assert!(slot["case_id"].is_string(), "{slot}");
        assert_ne!(slot["reservation"]["state"], "pending_claim");
        return;
    }
    sim.insert_into_ie(SimCartridge::blank("A/B", 1 << 20), 1)
        .unwrap();
    sim.set_ie_station_open(false).unwrap();
    assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
    assert_eq!(status(deposit).await["result"], "door_inventory_conflict");
    let case = serde_json::from_value(view().await["slots"][1]["case_id"].clone()).unwrap();
    let refused = request(Some(export), None).await;
    assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
    assert_eq!(
        status(refused).await["result"],
        "door_preconditions_not_met"
    );
    assert!(active.device.ie_door_cycle(refused).unwrap().is_none());
    let inspection = request(None, Some(case)).await;
    assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
    sim.remove_from_ie(1).unwrap();
    sim.set_ie_station_open(false).unwrap();
    assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
    let reconcile = async |request: &RemovalReconciliation| {
        catalog
            .reconcile_ie_removal(domain, &serial, route, operator, request)
            .await
            .unwrap()
    };
    let removed = RemovalReconciliation {
        request_id: Uuid::new_v4(),
        case_id: case,
        address: IE_START + 1,
        original_generation: case,
        removal_id: inspection,
    };
    assert_eq!(reconcile(&removed).await["status"], "unclaimed_slot_empty");
    let pickup = request(Some(export), None).await;
    assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
    sim.remove_from_ie(0).unwrap();
    if fault == Scenario::MissingGeneration {
        sim.lose_empty_ie_generation(0);
    } else if matches!(
        fault,
        Scenario::HiddenGeneration | Scenario::ChangedEmptyGeneration
    ) {
        sim.hide_ie_generation(Some(IE_START));
    } else if fault == Scenario::MissingIdentity {
        sim.change_last_event_identity(None);
    } else if fault != Scenario::MissingClose {
        sim.insert_into_ie(SimCartridge::blank("OTHER2L8", 1 << 20), 0)
            .unwrap();
        if fault == Scenario::ReplacementConflict {
            sim.change_last_event_identity(Some(Uuid::new_v4()));
        }
    }
    sim.set_ie_station_open(false).unwrap();
    if fault == Scenario::MissingClose {
        sim.forget_close_generation(IE_START);
        sim.advance_empty_generation(0);
    }
    assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
    if matches!(
        fault,
        Scenario::MissingClose
            | Scenario::ChangedEmptyGeneration
            | Scenario::HiddenGeneration
            | Scenario::MissingGeneration
            | Scenario::MissingIdentity
            | Scenario::ReplacementConflict
    ) {
        let slot = &view().await["slots"][0];
        assert!(
            slot["case_id"].is_string() && slot["reservation"].is_object(),
            "{slot}"
        );
        let attempt = RemovalReconciliation {
            request_id: Uuid::new_v4(),
            case_id: serde_json::from_value(slot["case_id"].clone()).unwrap(),
            address: IE_START,
            original_generation: export,
            removal_id: pickup,
        };
        assert!(
            catalog
                .reconcile_ie_removal(domain, &serial, route, operator, &attempt)
                .await
                .is_err()
        );
        if matches!(
            fault,
            Scenario::HiddenGeneration | Scenario::ChangedEmptyGeneration
        ) {
            sim.hide_ie_generation(None);
            if fault == Scenario::ChangedEmptyGeneration {
                sim.advance_empty_generation(0);
            }
            let sample = crate::daemon::executor::management::capture_changer(
                &active.device,
                &serial,
                &worker.drives,
                claim.node,
                claim.round,
            )
            .unwrap();
            catalog
                .record_changer_inventory_sample(
                    &serial,
                    route,
                    claim,
                    &sample.observation,
                    sample.element_placements.as_ref().map(|p| &p.slots),
                )
                .await
                .unwrap();
            if fault == Scenario::ChangedEmptyGeneration {
                assert!(
                    catalog
                        .reconcile_ie_removal(domain, &serial, route, operator, &attempt)
                        .await
                        .is_err()
                );
                assert!(view().await["slots"][0]["reservation"].is_object());
                return;
            }
            assert_eq!(reconcile(&attempt).await["status"], "picked_up");
            assert!(view().await["slots"][0]["reservation"].is_null());
        }
        return;
    }
    assert_eq!(
        status(pickup).await["result"],
        "replacement_pending_verification"
    );
    let case = serde_json::from_value(view().await["slots"][0]["case_id"].clone()).unwrap();
    let swap = RemovalReconciliation {
        request_id: Uuid::new_v4(),
        case_id: case,
        address: IE_START,
        original_generation: export,
        removal_id: pickup,
    };
    let publish = async |conflict: bool| {
        let mut sample = crate::daemon::executor::management::capture_changer(
            &active.device,
            &serial,
            &worker.drives,
            claim.node,
            claim.round,
        )
        .unwrap();
        if conflict {
            let row = sample.observation["volumes"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|r| r["address"] == IE_START)
                .unwrap();
            row["media_identity"] = serde_json::json!(Uuid::new_v4());
        }
        catalog
            .record_changer_inventory_sample(
                &serial,
                route,
                claim,
                &sample.observation,
                sample.element_placements.as_ref().map(|p| &p.slots),
            )
            .await
            .unwrap();
    };
    publish(true).await;
    assert!(
        catalog
            .reconcile_ie_removal(domain, &serial, route, operator, &swap)
            .await
            .is_err()
    );
    assert!(view().await["slots"][0]["reservation"].is_object());
    publish(false).await;
    let settled = reconcile(&swap).await;
    assert_eq!(settled["status"], "picked_up_and_deposited");
    assert_eq!(reconcile(&swap).await, settled);
    let slot = &view().await["slots"][0]["reservation"];
    assert_eq!(slot["state"], "pending_claim");
    assert_eq!(slot["barcode"], "OTHER2L8");
    assert_eq!(slot["generation"], settled["deposit_generation"]);

    // An unexpected removal and reinsertion during a neighboring door
    // isolates the deposit. Inspection must preserve its replacement too.
    request(None, None).await;
    assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
    let mut tape = sim.remove_from_ie(0).unwrap();
    tape.barcode = "A/B".into();
    sim.insert_into_ie(tape, 0).unwrap();
    sim.set_ie_station_open(false).unwrap();
    assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
    let case = serde_json::from_value(view().await["slots"][0]["case_id"].clone()).unwrap();
    let inspect = request(None, Some(case)).await;
    assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
    sim.remove_from_ie(0).unwrap();
    sim.insert_into_ie(SimCartridge::blank("OTHER2L8", 1 << 20), 0)
        .unwrap();
    sim.set_ie_station_open(false).unwrap();
    assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
    assert_eq!(
        status(inspect).await["result"],
        "replacement_pending_verification"
    );
    let next = RemovalReconciliation {
        request_id: Uuid::new_v4(),
        case_id: case,
        address: IE_START,
        original_generation: pickup,
        removal_id: inspect,
    };
    let next = reconcile(&next).await;
    assert_eq!(next["status"], "picked_up_and_deposited");
    assert!(next["deposit_case_id"].is_string());
    assert_eq!(reconcile(&swap).await, settled);
    let slot = &view().await["slots"][0];
    assert_eq!(
        slot["reservation"]["generation"],
        serde_json::json!(inspect)
    );
    assert_eq!(slot["reservation"]["state"], "needs_reconciliation");
    assert_eq!(slot["case_id"], next["deposit_case_id"]);
}
