//! Reload keeps the original release and every device's separately issued claim.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Step {
    Waiting,
    Issued {
        claim: DriveReadClaim,
        ticket: Uuid,
        prior: Option<DriveReadClaim>,
    },
    Verified(DriveReadClaim),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reload {
    operation: Uuid,
    release: Uuid,
    devices: std::collections::BTreeMap<String, Step>,
}

pub(crate) enum DeviceReload {
    Waiting(Uuid),
    Issued {
        operation: Uuid,
        claim: DriveReadClaim,
        predecessor: Option<DriveReadClaim>,
    },
}

fn key(ns: Uuid, serial: &str) -> Vec<u8> {
    let mut key = state_key(ns, serial);
    key.push(b'a');
    key
}

async fn current(tr: &Transaction, row: &LibraryHandoff) -> Result<Reload> {
    let reload: Reload = load(tr, &key(row.namespace, &row.library_serial))
        .await?
        .ok_or(CatalogError::Corrupt("逐设备加载缺少原操作记录"))?;
    if reload.operation != row.operation
        || Some(reload.release) != row.release
        || !reload.devices.keys().eq(row.devices.iter())
    {
        return Err(CatalogError::Corrupt(
            "逐设备加载原操作、交还或设备范围改变",
        ));
    }
    for step in reload.devices.values() {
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
    Ok(reload)
}

async fn require_new_round(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    device: &str,
    claim: DriveReadClaim,
) -> Result<()> {
    let previous = if device == serial {
        recall::settled_release_claim(tr, ns, serial).await?
    } else {
        require_device_at(tr, ns, serial, device).await?;
        drive_read_owner::current(tr, &drive_read_owner::owner_key(ns, serial, device))
            .await?
            .map(|row| row.claim)
    };
    if previous.is_some_and(|previous| previous.round >= claim.round) {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

impl ManagedCatalog {
    pub(crate) async fn begin_drive_ha_reload(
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
                                let reload = current(&tr, &existing).await?;
                                existing.phase = LibraryHandoffPhase::Loading;
                                if !reload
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
                        let reload = Reload {
                            operation,
                            release,
                            devices: row
                                .devices
                                .iter()
                                .cloned()
                                .map(|device| (device, Step::Waiting))
                                .collect(),
                        };
                        row.operation = operation;
                        row.release = Some(release);
                        row.phase = LibraryHandoffPhase::Loading;
                        row.attempt_key = None;
                        row.detail = None;
                        write(&tr, &key(ns, serial), &reload)?;
                        save(&tr, &row);
                        Ok(row)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn reset_offline_drive_reload(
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
                                        LibraryHandoffPhase::Loading | LibraryHandoffPhase::Blocked
                                    )
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        if row.devices != empty_devices
                            || activation_at(&tr, ns, serial).await?.devices != empty_devices
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        require_drained_at(&tr, ns, serial).await?;
                        let mut reload = current(&tr, &row).await?;
                        for step in reload.devices.values_mut() {
                            *step = Step::Waiting;
                        }
                        row.phase = LibraryHandoffPhase::Loading;
                        row.owner_epoch =
                            crate::scsi::reservation::ReservationKey(row.release_key).round();
                        row.attempt_key = None;
                        row.detail = None;
                        write(&tr, &key(ns, serial), &reload)?;
                        save(&tr, &row);
                        Ok(row)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn drive_reload_work(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
    ) -> Result<Option<DeviceReload>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        let Some(row) = read_at(&tr, ns, serial, None).await?.filter(|row| {
            matches!(
                row.phase,
                LibraryHandoffPhase::Loading | LibraryHandoffPhase::Blocked
            )
        }) else {
            return Ok(None);
        };
        let reload = current(&tr, &row).await?;
        match reload.devices.get(device) {
            Some(Step::Waiting) if row.phase == LibraryHandoffPhase::Loading => {
                Ok(Some(DeviceReload::Waiting(row.operation)))
            }
            Some(Step::Issued { claim, prior, .. }) => Ok(Some(DeviceReload::Issued {
                operation: row.operation,
                claim: *claim,
                predecessor: *prior,
            })),
            Some(Step::Verified(claim)) => Ok(Some(DeviceReload::Issued {
                operation: row.operation,
                claim: *claim,
                predecessor: None,
            })),
            _ => Err(CatalogError::OwnerFenced),
        }
    }

    pub(crate) async fn issue_drive_reload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        operation: Uuid,
        claim: DriveReadClaim,
        takeover: Option<(DriveReadClaim, DriveReadClaim)>,
    ) -> Result<bool> {
        claim.validate()?;
        if let Some((previous, holder)) = takeover {
            if previous.round >= claim.round
                || previous.node == claim.node
                || holder.node == claim.node
                || holder.round > previous.round
            {
                return Err(CatalogError::OwnerFenced);
            }
        }
        let ticket = Uuid::new_v4();
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let row = read_at(&tr, ns, serial, None)
                            .await?
                            .filter(|row| {
                                row.operation == operation
                                    && (row.phase == LibraryHandoffPhase::Loading
                                        || (takeover.is_some()
                                            && row.phase == LibraryHandoffPhase::Blocked))
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        require_new_round(&tr, ns, serial, device, claim).await?;
                        let mut reload = current(&tr, &row).await?;
                        let state = reload
                            .devices
                            .get_mut(device)
                            .ok_or(CatalogError::OwnerFenced)?;
                        let proposed = Step::Issued {
                            claim,
                            ticket,
                            prior: takeover.map(|(_, holder)| holder),
                        };
                        if *state == proposed {
                            return Ok(true);
                        }
                        let available = match (*state, takeover) {
                            (Step::Waiting, None) => true,
                            (Step::Issued { claim, prior, .. }, Some((original, holder))) => {
                                claim == original && (holder == claim || prior == Some(holder))
                            }
                            (Step::Verified(claim), Some((original, holder))) => {
                                claim == original && holder == claim
                            }
                            _ => false,
                        };
                        if !available {
                            return Ok(false);
                        }
                        *state = proposed;
                        write(&tr, &key(ns, serial), &reload)?;
                        Ok(true)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn block_drive_reload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        operation: Uuid,
        issued: Option<DriveReadClaim>,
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
                                        LibraryHandoffPhase::Loading | LibraryHandoffPhase::Blocked
                                    )
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        let saved = current(&tr, &row).await?;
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

    pub(crate) async fn require_drive_reload_issue(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        operation: Uuid,
        claim: DriveReadClaim,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        let row = read_at(&tr, ns, serial, None)
            .await?
            .filter(|row| {
                row.operation == operation
                    && matches!(
                        row.phase,
                        LibraryHandoffPhase::Loading | LibraryHandoffPhase::Blocked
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

    pub(crate) async fn confirm_drive_reload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        operation: Uuid,
        claim: DriveReadClaim,
        evidence: &DeviceReloadEvidence,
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
                                    drive_read_owner::current(
                                        &tr, &drive_read_owner::owner_key(ns, serial, device),
                                    ).await?.is_some_and(|record| record.claim == claim)
                                };
                                if !confirmed {
                                    return Err(CatalogError::OwnerFenced);
                                }
                                return Ok(());
                            }
                            if !matches!(row.phase, LibraryHandoffPhase::Loading | LibraryHandoffPhase::Blocked) {
                                return Err(CatalogError::OwnerFenced);
                            }
                            let mut reload = current(&tr, &row).await?;
                            let phase = reload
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
                                DeviceReloadEvidence::Changer(inventory) if device == serial => {
                                    recall::store_reloaded_changer_at(&tr, ns, serial, claim)
                                        .await?;
                                    row.attempt_key = Some(claim.reservation().0);
                                    row.owner_epoch = claim.round;
                                    let phase = row.phase;
                                    row.phase = LibraryHandoffPhase::Loading;
                                    save(&tr, &row);
                                    library_observations::commit_changer_inventory_at(
                                        &tr, ns, serial, claim, inventory,
                                    )
                                    .await?;
                                    row.phase = phase;
                                    save(&tr, &row);
                                }
                                DeviceReloadEvidence::Drive { volume, densities }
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
                                    let owner_key = drive_read_owner::owner_key(ns, serial, device);
                                    drive_read_owner::store(
                                        &tr,
                                        &owner_key,
                                        drive_read_owner::Record {
                                            claim,
                                            phase,
                                            densities: densities.0,
                                            write_densities: densities.1,
                                            write_after_unix_ms: None,
                                        },
                                    )?;
                                }
                                _ => return Err(CatalogError::OwnerFenced),
                            }
                            *phase = Step::Verified(claim);
                            if reload
                                .devices
                                .values()
                                .all(|step| matches!(step, Step::Verified(_)))
                            {
                                for (device, step) in &reload.devices {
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
                                        drive_read_owner::current(
                                            &tr,
                                            &drive_read_owner::owner_key(ns, serial, device),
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
                                write(&tr, &key(ns, serial), &reload)?;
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

pub(crate) enum DeviceReloadEvidence {
    Changer(serde_json::Value),
    Drive {
        volume: Option<Uuid>,
        densities: (u16, u16),
    },
}
