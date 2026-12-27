use super::*;
use crate::managed_catalog::drive_ownership::{self, Phase, recall};

mod acquire;
pub(crate) use acquire::{DeviceAcquireEvidence, DeviceAcquireWork};

fn activation_key(ns: Uuid, serial: &str) -> Vec<u8> {
    library_prefix(ns, serial, b'4')
}

fn drain_key(ns: Uuid, serial: &str) -> Vec<u8> {
    let mut key = state_key(ns, serial);
    key.push(b'd');
    key
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Activation {
    release: Option<Uuid>,
    devices: Vec<String>,
}

#[derive(Copy, Clone, Serialize, Deserialize)]
enum DeviceRelease {
    Waiting(Option<DeviceClaim>),
    Issued(DeviceClaim),
    Verified,
}

#[derive(Serialize, Deserialize)]
struct Drain {
    operation: Uuid,
    steps: std::collections::BTreeMap<String, DeviceRelease>,
}

async fn load<T: serde::de::DeserializeOwned>(tr: &Transaction, key: &[u8]) -> Result<Option<T>> {
    tr.get(key, false)
        .await?
        .map(|bytes| {
            serde_json::from_slice(&bytes)
                .map_err(|_| CatalogError::Corrupt("带库驱动器级交还检查点无效"))
        })
        .transpose()
}

fn write<T: Serialize>(tr: &Transaction, key: &[u8], value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value)
        .map_err(|_| CatalogError::Invalid("带库驱动器级交还检查点无法编码"))?;
    tr.set(key, &bytes);
    Ok(())
}

pub(in crate::managed_catalog) async fn allow_inflight(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<bool> {
    Ok(match read_at(tr, ns, serial, None).await? {
        None => true,
        Some(row) if row.phase == LibraryHandoffPhase::Online => true,
        Some(row) if row.phase == LibraryHandoffPhase::Releasing => {
            routing::drive_mode_at(tr, serial).await?
        }
        _ => false,
    })
}

pub(in crate::managed_catalog) async fn require_unsealed(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<()> {
    if tr.get(&drain_key(ns, serial), false).await?.is_some() {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn require_admitting(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<()> {
    if routing::drive_mode_at(tr, serial).await?
        && read_at(tr, ns, serial, None)
            .await?
            .is_some_and(|row| row.phase != LibraryHandoffPhase::Online)
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

pub(in crate::managed_catalog) fn publish_native_activation_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    devices: &[String],
) -> Result<()> {
    write(
        tr,
        &activation_key(ns, serial),
        &Activation {
            release: None,
            devices: devices.to_vec(),
        },
    )
}

async fn activation_at(tr: &Transaction, ns: Uuid, serial: &str) -> Result<Activation> {
    let active = load::<Activation>(tr, &activation_key(ns, serial))
        .await?
        .ok_or(CatalogError::Corrupt("驱动器级 HA 启用记录缺失"))?;
    if !(2..=65).contains(&active.devices.len())
        || !active.devices.windows(2).all(|pair| pair[0] < pair[1])
        || !active.devices.iter().any(|device| device == serial)
        || active.release.is_some_and(|id| id.is_nil())
    {
        return Err(CatalogError::Corrupt(
            "驱动器级 HA 启用设备或原交还记录不符",
        ));
    }
    if active.release.is_none() {
        let certificate = tr
            .get(&routing::certificate_key(serial), false)
            .await?
            .ok_or(CatalogError::Corrupt("原生逐驱激活证明缺失"))?;
        if certificate.first() == Some(&b'O') {
            library_registry::onboard_device_certificate(
                &certificate,
                ns,
                serial,
                &active.devices,
            )?;
        } else {
            native_init::native_device_certificate(&certificate, ns, serial, &active.devices)?;
        }
    }
    Ok(active)
}

pub(super) async fn native_activation_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    devices: &[String],
) -> Result<bool> {
    if !routing::drive_mode_at(tr, serial).await? {
        return Ok(false);
    }
    let active = activation_at(tr, ns, serial).await?;
    Ok(active.release.is_none() && active.devices == devices)
}

pub(in crate::managed_catalog) async fn require_device_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    drive: &str,
) -> Result<()> {
    let active = activation_at(tr, ns, serial).await?;
    if drive == serial || !active.devices.iter().any(|serial| serial == drive) {
        return Err(CatalogError::Invalid("目标驱动器不属于当前物理带库"));
    }
    Ok(())
}

pub(crate) enum DeviceReleaseWork {
    Release(ReservationKey),
    Observe,
}

pub(in crate::managed_catalog) async fn devices_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Vec<String>> {
    Ok(activation_at(tr, ns, serial).await?.devices)
}

impl ManagedCatalog {
    pub async fn drive_ha_devices(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
    ) -> Result<Option<Vec<String>>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        if !routing::drive_mode_at(&tr, serial).await? {
            return Ok(None);
        }
        Ok(Some(devices_at(&tr, ns, serial).await?))
    }

    #[cfg(feature = "hardware-fault-tests")]
    pub(crate) async fn drive_ha_releasing(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        Ok(read_at(&tr, ns, serial, None)
            .await?
            .is_some_and(|row| row.phase == LibraryHandoffPhase::Releasing))
    }

    pub(crate) async fn drive_ha_admitting(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        require_admitting(&tr, ns, serial).await
    }

    pub(crate) async fn begin_drive_ha_release(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        operation: Uuid,
    ) -> Result<LibraryHandoff> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns =
                            routing::require_expected_active_namespace(&tr, serial, Some(route))
                                .await?;
                        if operation.is_nil() || !routing::drive_mode_at(&tr, serial).await? {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if let Some(saved) = read_at(&tr, ns, serial, Some(operation)).await? {
                            return if saved.release.is_none() {
                                Ok(saved)
                            } else {
                                Err(CatalogError::Invalid("操作 ID 已用于加载"))
                            };
                        }
                        if library_registry::pending_onboard_at(&tr, serial).await?.is_some() {
                            return Err(CatalogError::OnboardPaused);
                        }
                        require_admitting(&tr, ns, serial).await?;
                        // Reacquire verifies a loaded drive using its LTFS volume
                        // identity. A preloaded unassigned cartridge has none.
                        moves::onboard_homes::require_library_returned_at(&tr, ns, serial).await?;
                        if let Some(gate) = shared_ie::mechanical_gate_at(&tr, ns, serial).await?
                            && let Some(task) = shared_ie::shared_gate_from(&tr, ns, serial, gate).await?
                        {
                            let operation = task["operation"].as_str()
                                .and_then(|id| Uuid::parse_str(id).ok())
                                .ok_or(CatalogError::Corrupt("共享 I/E 原操作身份无效"))?;
                            return Err(CatalogError::LibraryHandoffBusy(vec![operation]));
                        }
                        shared_ie::require_handoff_manifest_at(&tr, ns, serial, operation).await?;
                        let activation = activation_at(&tr, ns, serial).await?;
                        for drive in activation.devices.iter().filter(|device| *device != serial) {
                            let owner = drive_ownership::current(
                                &tr,
                                &drive_ownership::owner_key(ns, serial, drive),
                            )
                            .await?;
                            if owner.is_some_and(|record| {
                                matches!(record.phase, Phase::UnassignedLoaded | Phase::Fencing { prior_unassigned: true, .. })
                            }) {
                                return Err(CatalogError::Invalid("未分池的已装载磁带须先归槽，再交还带库"));
                            }
                        }
                        let fallback = if let Some(release) = activation.release {
                            let origin = read_at(&tr, ns, serial, Some(release))
                                .await?
                                .filter(|row| {
                                    row.phase == LibraryHandoffPhase::Released
                                        && row.devices == activation.devices
                                })
                                .ok_or(CatalogError::Incomplete)?;
                            ReservationKey(origin.release_key)
                        } else {
                            ReservationKey(0)
                        };
                        // A virgin library can have no previous changer claim.
                        // Each device's actual claim is captured during draining.
                        let key = recall::release_claim(&tr, ns, serial)
                            .await?
                            .map_or(fallback, DeviceClaim::reservation);
                        let original = LibraryHandoff {
                            library_serial: serial.to_owned(),
                            namespace: ns,
                            operation,
                            release: None,
                            phase: LibraryHandoffPhase::Releasing,
                            release_key: key.0,
                            release_retry_used: false,
                            attempt_key: None,
                            owner_epoch: key.round(),
                            devices: activation.devices,
                            detail: Some("正在排空原设备操作".into()),
                        };
                        crate::managed_catalog::control::library_observations::invalidate_element_placements(&tr, ns, serial);
                        save(&tr, &original);
                        Ok(original)
                    }
                    .await,
                )
            })
            .await?
    }

    /// Seal the original operation only after all persisted work is settled.
    /// Actor serialization then accounts for commands already in the kernel.
    pub(crate) async fn drive_release_work(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        claim: Option<DeviceClaim>,
    ) -> Result<Option<(Uuid, DeviceReleaseWork)>> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns =
                            routing::require_expected_active_namespace(&tr, serial, Some(route))
                                .await?;
                        if !routing::drive_mode_at(&tr, serial).await? {
                            return Ok(None);
                        }
                        let Some(mut row) = read_at(&tr, ns, serial, None)
                            .await?
                            .filter(|row| row.phase == LibraryHandoffPhase::Releasing)
                        else {
                            return Ok(None);
                        };
                        require_drained_at(&tr, ns, serial).await?;
                        let key = drain_key(ns, serial);
                        let mut drain = match load::<Drain>(&tr, &key).await? {
                            Some(drain) if drain.operation == row.operation => drain,
                            Some(_) => {
                                return Err(CatalogError::Corrupt("整库交还与原排空操作不符"));
                            }
                            None => {
                                let mut steps = std::collections::BTreeMap::new();
                                for id in &row.devices {
                                    let owner = if id == serial {
                                        recall::settled_release_claim(&tr, ns, serial).await?
                                    } else {
                                        let record = drive_ownership::current(
                                            &tr,
                                            &drive_ownership::owner_key(ns, serial, id),
                                        )
                                        .await?;
                                        if record.is_some_and(|r| {
                                            matches!(
                                                r.phase,
                                                Phase::Fencing { .. } | Phase::Draining { .. }
                                            )
                                        }) {
                                            return Err(CatalogError::PoolBusy);
                                        }
                                        record.map(|r| r.claim)
                                    };
                                    steps.insert(id.clone(), DeviceRelease::Waiting(owner));
                                }
                                let drain = Drain {
                                    operation: row.operation,
                                    steps,
                                };
                                write(&tr, &key, &drain)?;
                                row.detail = Some("排空已确认，等待全部设备预留交还核验".into());
                                save(&tr, &row);
                                drain
                            }
                        };
                        let step = drain
                            .steps
                            .get_mut(device)
                            .ok_or(CatalogError::OwnerFenced)?;
                        let work = match *step {
                            DeviceRelease::Waiting(Some(owner)) if claim == Some(owner) => {
                                *step = DeviceRelease::Issued(owner);
                                write(&tr, &key, &drain)?;
                                DeviceReleaseWork::Release(owner.reservation())
                            }
                            DeviceRelease::Waiting(None) => DeviceReleaseWork::Observe,
                            // Only this actor knows that its original PR command
                            // returned. A different actor could see the key gone
                            // before the original in-flight command has settled.
                            DeviceRelease::Issued(owner) if claim == Some(owner) => {
                                DeviceReleaseWork::Observe
                            }
                            DeviceRelease::Waiting(Some(_))
                            | DeviceRelease::Issued(_)
                            | DeviceRelease::Verified => {
                                return Ok(None);
                            }
                        };
                        Ok(Some((row.operation, work)))
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn confirm_drive_release_device(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        operation: Uuid,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns =
                            routing::require_expected_active_namespace(&tr, serial, Some(route))
                                .await?;
                        let mut row = read_at(&tr, ns, serial, None)
                            .await?
                            .filter(|row| row.operation == operation)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if row.phase == LibraryHandoffPhase::Released {
                            return Ok(());
                        }
                        let key = drain_key(ns, serial);
                        let mut drain = load::<Drain>(&tr, &key)
                            .await?
                            .filter(|saved| saved.operation == operation)
                            .ok_or(CatalogError::OwnerFenced)?;
                        let step = drain
                            .steps
                            .get_mut(device)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if matches!(step, DeviceRelease::Waiting(Some(_))) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        *step = DeviceRelease::Verified;
                        write(&tr, &key, &drain)?;
                        if drain
                            .steps
                            .values()
                            .all(|step| matches!(step, DeviceRelease::Verified))
                        {
                            require_drained_at(&tr, ns, serial).await?;
                            row.phase = LibraryHandoffPhase::Released;
                            row.detail = None;
                            save(&tr, &row);
                        }
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn require_offline_drive_release_drained(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        operation: Uuid,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        require_drained_at(&tr, ns, serial).await?;
        let row = read_at(&tr, ns, serial, None)
            .await?
            .ok_or(CatalogError::OwnerFenced)?;
        if row.operation != operation || row.phase != LibraryHandoffPhase::Releasing {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(())
    }

    pub(crate) async fn complete_offline_drive_release(
        &self,
        route: ActiveLibraryRoute,
        original: &LibraryHandoff,
        observed: &[String],
    ) -> Result<LibraryHandoff> {
        let serial = &original.library_serial;
        if original.phase != LibraryHandoffPhase::Releasing || original.devices != observed {
            return Err(CatalogError::OwnerFenced);
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let mut completed = original.clone();
                        completed.phase = LibraryHandoffPhase::Released;
                        completed.detail = None;
                        if read_at(&tr, ns, serial, Some(original.operation))
                            .await?
                            .as_ref()
                            == Some(&completed)
                        {
                            return Ok(completed);
                        }
                        if read_at(&tr, ns, serial, None).await?.as_ref() != Some(original)
                            || activation_at(&tr, ns, serial).await?.devices != observed
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        require_drained_at(&tr, ns, serial).await?;
                        let drain = Drain {
                            operation: original.operation,
                            steps: observed
                                .iter()
                                .cloned()
                                .map(|device| (device, DeviceRelease::Verified))
                                .collect(),
                        };
                        write(&tr, &drain_key(ns, serial), &drain)?;
                        save(&tr, &completed);
                        Ok(completed)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}
