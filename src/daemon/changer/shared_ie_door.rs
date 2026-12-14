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
                            } else if let Some(generation) = task.target_generation {
                                target.export_enabled == Some(true)
                                    && target.is_data_medium()
                                    && device.ie_slot_generation(task.target) == Some(generation)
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
                if decision == DoorDecision::Approved && device.ie_door_revision() != revision {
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
                                (generation, row.volume_tag.as_deref().filter(|_| row.full))
                            })
                        });
                    if device.ie_door_cycle(task.request.request_id)?.as_ref() != Some(&cycle) {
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
                let placement = device.ie_slot_generation(task.target);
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

#[tokio::test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
async fn malformed_neighbor_refuses_pickup_then_inspection_and_replacement_settle() {
    use crate::managed_catalog::{DoorRequest, ManagedCatalog, RemovalReconciliation};
    use crate::scsi::sim::{IE_START, SimCartridge, SimLibrary};
    use uuid::Uuid;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let sim = SimLibrary::new(1, 2, 2);
    let operator = Uuid::new_v4();
    let export = Uuid::new_v4();
    let (serial, domain, route, claim) = catalog
        .two_slot_pickup_fixture(&sim, operator, export)
        .await;
    let permit = Arc::new(Permission::default());
    assert!(permit.renew(
        claim.round,
        Phase::Serving,
        Instant::now() + Duration::from_secs(60)
    ));
    let dev = sim.changer_as(u32::from(claim.node));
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
    let deposit = request(None, None).await;
    assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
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
    sim.insert_into_ie(SimCartridge::blank("OTHER2L8", 1 << 20), 0)
        .unwrap();
    sim.set_ie_station_open(false).unwrap();
    assert!(worker.poll_ie_door(&mut active, &permit).await.unwrap());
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
