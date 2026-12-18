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
    let (map, mut rows) = crate::daemon::executor::management::changer_snapshot::test_inventory();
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
