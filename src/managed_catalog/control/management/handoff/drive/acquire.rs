//! Library acquire checkpoints retain the original release and each device's claim.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Step {
    Waiting,
    Issued {
        claim: DeviceClaim,
        ticket: Uuid,
        prior: Option<DeviceClaim>,
    },
    Verified(DeviceClaim),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AcquireCheckpoint {
    operation: Uuid,
    release: Uuid,
    devices: std::collections::BTreeMap<String, Step>,
    // A successor may report the missing reservation before the issuer
    // reports local refusal. Never lift another device's block with it.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    blockers: std::collections::BTreeMap<String, Option<Uuid>>,
}

// Only the caller that made this exact transition may undo it, and
// only with positive local proof that no write reached the transport.
pub(crate) struct AcquireTicket {
    id: Uuid,
    previous: Step,
    binding: Option<Vec<u8>>,
}

pub(crate) enum DeviceAcquireWork {
    Waiting(Uuid),
    Issued(Uuid, DeviceClaim),
}

fn key(ns: Uuid, serial: &str) -> Vec<u8> {
    let mut key = state_key(ns, serial);
    key.push(b'a');
    key
}

async fn current(tr: &Transaction, row: &LibraryHandoff) -> Result<AcquireCheckpoint> {
    let checkpoint: AcquireCheckpoint = load(tr, &key(row.namespace, &row.library_serial))
        .await?
        .ok_or(CatalogError::Corrupt("逐设备加载缺少原操作记录"))?;
    if checkpoint.operation != row.operation
        || Some(checkpoint.release) != row.release
        || !checkpoint.devices.keys().eq(row.devices.iter())
    {
        return Err(CatalogError::Corrupt(
            "逐设备加载原操作、交还或设备范围改变",
        ));
    }
    for step in checkpoint.devices.values() {
        match step {
            Step::Waiting => {}
            Step::Verified(claim) => claim.validate()?,
            Step::Issued {
                claim,
                ticket,
                prior,
            } => {
                claim.validate()?;
                if ticket.is_nil() {
                    return Err(CatalogError::Corrupt("设备加载发令身份为空"));
                }
                if let Some(prior) = prior {
                    prior.validate()?;
                    if prior.node == claim.node || prior.round >= claim.round {
                        return Err(CatalogError::Corrupt("设备加载前任代次无效"));
                    }
                }
            }
        }
    }
    Ok(checkpoint)
}

async fn require_new_round(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    device: &str,
    claim: DeviceClaim,
) -> Result<()> {
    let previous = if device == serial {
        recall::settled_release_claim(tr, ns, serial).await?
    } else {
        require_device_at(tr, ns, serial, device).await?;
        drive_ownership::current(tr, &drive_ownership::owner_key(ns, serial, device))
            .await?
            .map(|row| row.claim)
    };
    if previous.is_some_and(|previous| previous.round >= claim.round) {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

impl ManagedCatalog {
    pub(crate) async fn begin_library_acquire(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        operation: Uuid,
        release: Uuid,
    ) -> Result<LibraryHandoff> {
        if operation.is_nil() || release.is_nil() || operation == release {
            return Err(CatalogError::Invalid("重新加载须固定原操作及原交还 UUID"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        if let Some(mut existing) =
                            read_at(&tr, ns, serial, Some(operation)).await?
                        {
                            if existing.release != Some(release) {
                                return Err(CatalogError::Invalid(
                                    "重新加载 UUID 已绑定另一项操作",
                                ));
                            }
                            if existing.phase == LibraryHandoffPhase::Blocked
                                && read_at(&tr, ns, serial, None).await?.as_ref() == Some(&existing)
                            {
                                let mut checkpoint = current(&tr, &existing).await?;
                                checkpoint.blockers.clear();
                                write(&tr, &key(ns, serial), &checkpoint)?;
                                existing.phase = LibraryHandoffPhase::Acquiring;
                                if !checkpoint
                                    .devices
                                    .values()
                                    .any(|step| matches!(step, Step::Issued { .. }))
                                {
                                    existing.detail = None;
                                }
                                save(&tr, &existing);
                            }
                            return Ok(existing);
                        }
                        let mut row = read_at(&tr, ns, serial, None)
                            .await?
                            .filter(|row| {
                                row.operation == release
                                    && row.phase == LibraryHandoffPhase::Released
                            })
                            .ok_or(CatalogError::Invalid("须引用当前逐设备交还回执"))?;
                        let activation = activation_at(&tr, ns, serial).await?;
                        if activation.devices != row.devices {
                            return Err(CatalogError::OwnerFenced);
                        }
                        require_drained_at(&tr, ns, serial).await?;
                        let checkpoint = AcquireCheckpoint {
                            operation,
                            release,
                            blockers: Default::default(),
                            devices: row
                                .devices
                                .iter()
                                .cloned()
                                .map(|device| (device, Step::Waiting))
                                .collect(),
                        };
                        row.operation = operation;
                        row.release = Some(release);
                        row.phase = LibraryHandoffPhase::Acquiring;
                        row.attempt_key = None;
                        row.detail = None;
                        write(&tr, &key(ns, serial), &checkpoint)?;
                        save(&tr, &row);
                        Ok(row)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn reset_offline_library_acquire(
        &self,
        route: ActiveLibraryRoute,
        expected: &LibraryHandoff,
        empty_devices: &[String],
    ) -> Result<LibraryHandoff> {
        let serial = &expected.library_serial;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let mut row = read_at(&tr, ns, serial, None)
                            .await?
                            .filter(|row| {
                                row.operation == expected.operation
                                    && row.release == expected.release
                                    && matches!(
                                        row.phase,
                                        LibraryHandoffPhase::Acquiring
                                            | LibraryHandoffPhase::Blocked
                                    )
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        if row.devices != empty_devices
                            || activation_at(&tr, ns, serial).await?.devices != empty_devices
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        require_drained_at(&tr, ns, serial).await?;
                        let mut checkpoint = current(&tr, &row).await?;
                        checkpoint.blockers.clear();
                        for step in checkpoint.devices.values_mut() {
                            *step = Step::Waiting;
                        }
                        row.phase = LibraryHandoffPhase::Acquiring;
                        row.owner_epoch =
                            crate::scsi::reservation::ReservationKey(row.release_key).round();
                        row.attempt_key = None;
                        row.detail = None;
                        write(&tr, &key(ns, serial), &checkpoint)?;
                        save(&tr, &row);
                        Ok(row)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn device_acquire_work(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
    ) -> Result<Option<(DeviceAcquireWork, AcquireTicket)>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        let Some(row) = read_at(&tr, ns, serial, None).await?.filter(|row| {
            matches!(
                row.phase,
                LibraryHandoffPhase::Acquiring | LibraryHandoffPhase::Blocked
            )
        }) else {
            return Ok(None);
        };
        let checkpoint = current(&tr, &row).await?;
        let previous = *checkpoint
            .devices
            .get(device)
            .ok_or(CatalogError::OwnerFenced)?;
        let work = match previous {
            Step::Waiting if row.phase == LibraryHandoffPhase::Acquiring => {
                DeviceAcquireWork::Waiting(row.operation)
            }
            Step::Issued { claim, .. } | Step::Verified(claim) => {
                DeviceAcquireWork::Issued(row.operation, claim)
            }
            _ => return Err(CatalogError::OwnerFenced),
        };
        let binding = tr
            .get(
                &drive_ownership::predecessor_path_key(ns, serial, device),
                false,
            )
            .await?
            .map(|raw| raw.to_vec());
        Ok(Some((
            work,
            AcquireTicket {
                id: Uuid::new_v4(),
                previous,
                binding,
            },
        )))
    }

    pub(crate) async fn issue_device_acquire(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        operation: Uuid,
        claim: DeviceClaim,
        prior: Option<DeviceClaim>,
        path: Option<crate::scsi::reservation::FcPrNexus>,
        ticket: &AcquireTicket,
    ) -> Result<bool> {
        claim.validate()?;
        if prior
            .is_some_and(|previous| previous.node == claim.node || previous.round >= claim.round)
        {
            return Err(CatalogError::OwnerFenced);
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let row = read_at(&tr, ns, serial, None)
                            .await?
                            .filter(|row| {
                                row.operation == operation
                                    && (row.phase == LibraryHandoffPhase::Acquiring
                                        || (prior.is_some()
                                            && row.phase == LibraryHandoffPhase::Blocked))
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        require_new_round(&tr, ns, serial, device, claim).await?;
                        let mut checkpoint = current(&tr, &row).await?;
                        let state = checkpoint
                            .devices
                            .get_mut(device)
                            .ok_or(CatalogError::OwnerFenced)?;
                        let proposed = Step::Issued {
                            claim,
                            ticket: ticket.id,
                            prior,
                        };
                        if *state == proposed {
                            return Ok(true);
                        }
                        let available = match (*state, prior) {
                            (Step::Waiting, None) => true,
                            (
                                Step::Issued { claim, .. } | Step::Verified(claim),
                                Some(original),
                            ) => claim == original,
                            _ => false,
                        };
                        if !available
                            || *state != ticket.previous
                            || (ticket.binding.is_some() && path.is_none())
                        {
                            return Ok(false);
                        }
                        // Keep the exact issuing path even if the PR OUT reply is lost.
                        // The claim alone never proves ownership of a registration.
                        let binding = drive_ownership::predecessor_path_key(ns, serial, device);
                        if tr.get(&binding, false).await?.as_deref() != ticket.binding.as_deref() {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if let Some(path) = path {
                            tr.set(&binding, &serde_json::to_vec(&(claim, path)).unwrap());
                        } else {
                            tr.clear(&binding);
                        }
                        *state = proposed;
                        write(&tr, &key(ns, serial), &checkpoint)?;
                        Ok(true)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn cancel_unissued_acquire(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        operation: Uuid,
        ticket: &AcquireTicket,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let mut row = read_at(&tr, ns, serial, None)
                            .await?
                            .filter(|row| {
                                row.operation == operation
                                    && matches!(
                                        row.phase,
                                        LibraryHandoffPhase::Acquiring
                                            | LibraryHandoffPhase::Blocked
                                    )
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        let mut checkpoint = current(&tr, &row).await?;
                        let state = checkpoint
                            .devices
                            .get_mut(device)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if !matches!(*state, Step::Issued { ticket: id, .. } if id == ticket.id) {
                            return Ok(());
                        }
                        *state = ticket.previous;
                        if checkpoint.blockers.get(device) == Some(&Some(ticket.id)) {
                            checkpoint.blockers.remove(device);
                            if let Some((other, _)) = checkpoint.blockers.first_key_value() {
                                row.detail = Some(format!("设备 {other} 仍有未结清的加载阻塞"));
                            } else {
                                row.phase = LibraryHandoffPhase::Acquiring;
                                row.detail = None;
                            }
                            save(&tr, &row);
                        }
                        let binding = drive_ownership::predecessor_path_key(ns, serial, device);
                        if let Some(raw) = &ticket.binding {
                            tr.set(&binding, raw);
                        } else {
                            tr.clear(&binding);
                        }
                        write(&tr, &key(ns, serial), &checkpoint)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn block_device_acquire(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        operation: Uuid,
        issued: Option<DeviceClaim>,
        reason: &str,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let mut row = read_at(&tr, ns, serial, None)
                            .await?
                            .filter(|row| {
                                row.operation == operation
                                    && matches!(
                                        row.phase,
                                        LibraryHandoffPhase::Acquiring
                                            | LibraryHandoffPhase::Blocked
                                    )
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        let mut saved = current(&tr, &row).await?;
                        let matches = match (saved.devices.get(device), issued) {
                            (Some(Step::Waiting), None) => true,
                            (
                                Some(Step::Issued { claim, .. } | Step::Verified(claim)),
                                Some(expected),
                            ) => *claim == expected,
                            _ => false,
                        };
                        if !matches {
                            return Err(CatalogError::OwnerFenced);
                        }
                        // Legacy blocked checkpoints have no attribution. They still
                        // require explicit resubmission of the acquire request.
                        if row.phase != LibraryHandoffPhase::Blocked || !saved.blockers.is_empty() {
                            let source = match saved.devices.get(device) {
                                Some(Step::Issued { ticket, .. }) => Some(*ticket),
                                _ => None,
                            };
                            saved.blockers.insert(device.to_owned(), source);
                            write(&tr, &key(ns, serial), &saved)?;
                        }
                        row.phase = LibraryHandoffPhase::Blocked;
                        let detail = if let Some(claim) = issued {
                            format!(
                                "设备 {device} 原请求 PR {:016x} 未结清：{reason}",
                                claim.reservation().0
                            )
                        } else {
                            format!("设备 {device}：{reason}")
                        };
                        row.detail = Some(detail.chars().take(380).collect());
                        save(&tr, &row);
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn require_device_acquire_issue(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        operation: Uuid,
        claim: DeviceClaim,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        let row = read_at(&tr, ns, serial, None)
            .await?
            .filter(|row| {
                row.operation == operation
                    && matches!(
                        row.phase,
                        LibraryHandoffPhase::Acquiring | LibraryHandoffPhase::Blocked
                    )
            })
            .ok_or(CatalogError::OwnerFenced)?;
        match current(&tr, &row).await?.devices.get(device) {
            Some(Step::Issued { claim: saved, .. } | Step::Verified(saved)) if *saved == claim => {
                Ok(())
            }
            _ => Err(CatalogError::OwnerFenced),
        }
    }

    pub(crate) async fn confirm_device_acquire(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        operation: Uuid,
        claim: DeviceClaim,
        evidence: &DeviceAcquireEvidence,
    ) -> Result<()> {
        self.db
            .run(|tr, _| {
                Box::pin(async move {
                    requests::retry_result(
                        async {
                            let ns =
                                routing::require_drive_ha_namespace(&tr, serial, route).await?;
                            let mut row = read_at(&tr, ns, serial, None).await?
                                .filter(|row| row.operation == operation)
                                .ok_or(CatalogError::OwnerFenced)?;
                            if row.phase == LibraryHandoffPhase::Online {
                                let confirmed = if device == serial {
                                    row.attempt_key == Some(claim.reservation().0)
                                        && recall::ready_changer_at(&tr, ns, serial).await? == Some(claim)
                                } else {
                                    drive_ownership::current(
                                        &tr, &drive_ownership::owner_key(ns, serial, device),
                                    ).await?.is_some_and(|record| record.claim == claim)
                                };
                                if !confirmed {
                                    return Err(CatalogError::OwnerFenced);
                                }
                                return Ok(());
                            }
                            if !matches!(row.phase, LibraryHandoffPhase::Acquiring | LibraryHandoffPhase::Blocked) {
                                return Err(CatalogError::OwnerFenced);
                            }
                            let mut checkpoint = current(&tr, &row).await?;
                            let phase = checkpoint
                                .devices
                                .get_mut(device)
                                .ok_or(CatalogError::OwnerFenced)?;
                            if *phase == Step::Verified(claim) {
                                return Ok(());
                            }
                            if !matches!(*phase, Step::Issued { claim: expected, .. } if expected == claim) {
                                return Err(CatalogError::OwnerFenced);
                            }
                            require_drained_at(&tr, ns, serial).await?;
                            match evidence {
                                DeviceAcquireEvidence::Changer(inventory) if device == serial => {
                                    shared_ie::reconcile_handoff_manifest_at(
                                        &tr, ns, serial,
                                        row.release.ok_or(CatalogError::Corrupt("重新取得缺少原交还身份"))?,
                                        row.operation,
                                    ).await?;
                                    recall::store_acquired_changer_at(&tr, ns, serial, claim)
                                        .await?;
                                    row.attempt_key = Some(claim.reservation().0);
                                    row.owner_epoch = claim.round;
                                    let phase = row.phase;
                                    row.phase = LibraryHandoffPhase::Acquiring;
                                    save(&tr, &row);
                                    library_observations::commit_changer_inventory_at(
                                        &tr, ns, serial, claim, inventory,
                                    )
                                    .await?;
                                    row.phase = phase;
                                    save(&tr, &row);
                                }
                                DeviceAcquireEvidence::Drive { volume, densities }
                                    if device != serial =>
                                {
                                    let phase = if let Some(volume) = volume {
                                        let placement = verified_placement(&tr, *volume)
                                            .await?
                                            .ok_or(CatalogError::Incomplete)?;
                                        if placement.namespace != ns
                                            || placement.library_serial != serial
                                        {
                                            return Err(CatalogError::OwnerFenced);
                                        }
                                        Phase::Reading { volume: *volume }
                                    } else {
                                        Phase::Idle
                                    };
                                    let owner_key = drive_ownership::owner_key(ns, serial, device);
                                    drive_ownership::store(
                                        &tr,
                                        &owner_key,
                                        drive_ownership::Record {
                                            claim,
                                            phase,
                                            densities: densities.0,
                                            write_densities: densities.1,
                                            write_after_unix_ms: None,
                                            identity_wait: false,
                                            recall_mount: None,
                                        },
                                    )?;
                                }
                                _ => return Err(CatalogError::OwnerFenced),
                            }
                            *phase = Step::Verified(claim);
                            if checkpoint
                                .devices
                                .values()
                                .all(|step| matches!(step, Step::Verified(_)))
                            {
                                for (device, step) in &checkpoint.devices {
                                    let Step::Verified(expected) = step else {
                                        return Err(CatalogError::Incomplete);
                                    };
                                    let stored = if device == serial {
                                        if row.attempt_key != Some(expected.reservation().0)
                                            || row.owner_epoch != expected.round
                                        {
                                            return Err(CatalogError::OwnerFenced);
                                        }
                                        recall::ready_changer_at(&tr, ns, serial).await?
                                    } else {
                                        drive_ownership::current(
                                            &tr,
                                            &drive_ownership::owner_key(ns, serial, device),
                                        )
                                        .await?
                                        .map(|record| record.claim)
                                    };
                                    if stored != Some(*expected) {
                                        return Err(CatalogError::OwnerFenced);
                                    }
                                }
                                logical_libraries::require_acquire_reconciliation(&tr, &row)
                                    .await?;
                                row.phase = LibraryHandoffPhase::Online;
                                row.detail = None;
                                save(&tr, &row);
                                tr.clear(&drain_key(ns, serial));
                                tr.clear(&key(ns, serial));
                            } else {
                                write(&tr, &key(ns, serial), &checkpoint)?;
                            }
                            Ok(())
                        }
                        .await
                        .map_err(notifications::atomic_error),
                    )
                })
            })
            .await?
    }
}

pub(crate) enum DeviceAcquireEvidence {
    Changer(serde_json::Value),
    Drive {
        volume: Option<Uuid>,
        densities: (u16, u16),
    },
}
