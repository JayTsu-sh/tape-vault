use super::*;
use crate::library_release::{ReleaseBasis, ReleasePreview};
use crate::managed_catalog::control::replicated_pools;
use crate::managed_catalog::drive_ownership::{self, Phase, recall};
use sha2::{Digest, Sha256};

mod acquire;
mod media;
pub(crate) use acquire::{DeviceAcquireEvidence, DeviceAcquireWork};
pub(in crate::managed_catalog) use media::{release_checkpoint_scoped_at, release_loaded_index_at};

fn release_basis_key(ns: Uuid, serial: &str, operation: Uuid) -> Vec<u8> {
    let mut key = library_prefix(ns, serial, b'E');
    key.push(b'p');
    key.extend_from_slice(operation.as_bytes());
    key
}

async fn release_basis_at(tr: &Transaction, ns: Uuid, serial: &str) -> Result<ReleaseBasis> {
    let connection = tr
        .get(b"\xff\xff/connection_string", false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let connection =
        std::str::from_utf8(&connection).map_err(|_| CatalogError::Corrupt("FDB 集群标识无效"))?;
    let (cluster, _) = connection
        .split_once('@')
        .filter(|(cluster, _)| !cluster.is_empty())
        .ok_or(CatalogError::Corrupt("FDB 集群标识缺失"))?;
    let previous = read_at(tr, ns, serial, None)
        .await?
        .map(|row| row.operation);
    Ok(ReleaseBasis {
        cluster: format!("{:x}", Sha256::digest(cluster)),
        namespace: ns,
        previous,
        replica_scope: replicated_pools::release_revision_at(tr, ns).await?,
    })
}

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
    Issued { owner: DeviceClaim, attempt: Uuid },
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
    allow_writer_inflight(tr, ns, serial, None).await
}

/// Old body recovery may finish while the robot is still building its
/// inventory. Once there is a sealed maintenance plan all writer guards,
/// including takeover and nested paged recovery, require its live scope.
pub(in crate::managed_catalog) async fn allow_writer_inflight(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    volume: Option<Uuid>,
) -> Result<bool> {
    Ok(match read_at(tr, ns, serial, None).await? {
        None => true,
        Some(row) if row.phase == LibraryHandoffPhase::Online => true,
        Some(row) if row.phase == LibraryHandoffPhase::Releasing => {
            if let Some(volume) = volume
                && tr
                    .get(&active_volume::deferred_maintenance_key(volume), false)
                    .await?
                    .is_some()
            {
                require_unsealed(tr, ns, serial).await?;
                if !release_checkpoint_scoped_at(tr, ns, serial, volume).await? {
                    return Ok(false);
                }
            }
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
    InspectInventory {
        drives: Vec<String>,
        attempt: Uuid,
    },
    VerifyMedia {
        index: Option<ActiveIndexIdentity>,
        changer: DeviceClaim,
        attempt: Uuid,
    },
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

    #[cfg(feature = "fdb")]

    pub(crate) async fn drive_ha_admitting(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        require_admitting(&tr, ns, serial).await
    }

    pub(crate) async fn preview_drive_ha_release(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
    ) -> Result<ReleasePreview> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        if !routing::drive_mode_at(&tr, serial).await? {
            return Err(CatalogError::Invalid("交还需要逐驱动器模式"));
        }
        let basis = release_basis_at(&tr, ns, serial).await?;
        drop(tr);
        let mut pools = std::collections::BTreeMap::new();
        let mut after = None;
        loop {
            let tr = self.db.create_trx()?;
            let page = replicated_pools::release_impact_page_at(
                &tr,
                ns,
                serial,
                &basis.replica_scope,
                after.as_deref(),
            )
            .await?;
            pools.extend(page.items.into_iter().map(|pool| (pool.id, pool)));
            let Some(next) = page.next else {
                return Ok(ReleasePreview {
                    serial: serial.to_owned(),
                    basis,
                    replicated_pools: pools.into_values().collect(),
                });
            };
            after = Some(next);
        }
    }

    pub(crate) async fn begin_drive_ha_release(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        operation: Uuid,
    ) -> Result<LibraryHandoff> {
        self.begin_drive_ha_release_with_preview(serial, route, operation, None)
            .await
    }

    pub(crate) async fn begin_drive_ha_release_with_preview(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        operation: Uuid,
        expected: Option<&ReleaseBasis>,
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
                                if let Some(expected) = expected
                                    && load::<ReleaseBasis>(&tr, &release_basis_key(ns, serial, operation))
                                        .await?.as_ref() != Some(expected)
                                {
                                    Err(CatalogError::IdempotencyMismatch)
                                } else {
                                    Ok(saved)
                                }
                            } else {
                                Err(CatalogError::Invalid("操作 ID 已用于加载"))
                            };
                        }
                        if library_registry::pending_onboard_at(&tr, serial).await?.is_some() {
                            return Err(CatalogError::OnboardPaused);
                        }
                        if let Some(current) = read_at(&tr, ns, serial, None).await? {
                            match current.phase {
                                LibraryHandoffPhase::Releasing | LibraryHandoffPhase::Acquiring => {
                                    return Err(CatalogError::LibraryHandoffBusy(vec![current.operation]));
                                }
                                LibraryHandoffPhase::Released => {
                                    return Err(CatalogError::Invalid("带库已经交还"));
                                }
                                _ => {}
                            }
                        }
                        if let Some(expected) = expected
                            && release_basis_at(&tr, ns, serial).await? != *expected
                        {
                            return Err(CatalogError::ReleasePreviewChanged);
                        }
                        require_admitting(&tr, ns, serial).await?;
                        if let Some(gate) = shared_ie::mechanical_gate_at(&tr, ns, serial).await?
                            && let Some(task) = shared_ie::shared_gate_from(&tr, ns, serial, gate).await?
                        {
                            let operation = task["operation"].as_str()
                                .and_then(|id| Uuid::parse_str(id).ok())
                                .ok_or(CatalogError::Corrupt("共享 I/E 原操作身份无效"))?;
                            return Err(CatalogError::LibraryHandoffBusy(vec![operation]));
                        }
                        // The original intents and this phase change contend in the
                        // same FDB transaction. A busy release never closes admission.
                        require_idle_at(&tr, ns, serial, Some(operation)).await?;
                        let reads = read_activity::blocking_reads_at(&tr, ns, serial).await?;
                        if !reads.is_empty() {
                            return Err(CatalogError::LibraryHandoffBusy(reads));
                        }
                        if recall::changer_fencing_at(&tr, ns, serial).await?.is_some() {
                            return Err(CatalogError::PoolBusy);
                        }
                        let activation = activation_at(&tr, ns, serial).await?;
                        let mut unassigned_loaded = false;
                        for drive in activation.devices.iter().filter(|device| *device != serial) {
                            let owner = drive_ownership::current(
                                &tr,
                                &drive_ownership::owner_key(ns, serial, drive),
                            )
                            .await?;
                            if let Some(volume) = owner.as_ref().and_then(|owner| owner.loaded_volume()) {
                                volume_write_binding::require_deferred_release_work_at(&tr, ns, volume).await?;
                            }
                            match owner.map(|record| record.phase) {
                                Some(Phase::UnassignedLoaded) => unassigned_loaded = true,
                                Some(Phase::Fencing { .. } | Phase::Draining { .. }) => {
                                    return Err(CatalogError::PoolBusy);
                                }
                                _ => {}
                            }
                        }
                        // Check every device for in-flight work before reporting
                        // the prerequisites for returning an idle cartridge.
                        moves::onboard_homes::require_library_returned_at(&tr, ns, serial).await?;
                        if unassigned_loaded {
                            return Err(CatalogError::Invalid("未分池的已装载磁带须先归槽，再交还带库"));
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
                            media_proof_required: true,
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
                        if let Some(expected) = expected {
                            write(&tr, &release_basis_key(ns, serial, operation), expected)?;
                        }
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
        // A retry inside this FDB call may discover its own committed grant.
        // The actor has not received it or sent any device commands yet.
        let attempt = Uuid::new_v4();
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
                        require_idle_at(&tr, ns, serial, Some(row.operation)).await?;
                        let key = drain_key(ns, serial);
                        let mut drain = match load::<Drain>(&tr, &key).await? {
                            Some(drain) => {
                                media::require_sealed_at(&tr, ns, serial, &row).await?;
                                require_drain_identity(&drain, &row)?;
                                drain
                            }
                            None => {
                                if !row.media_proof_required {
                                    row.media_proof_required = true;
                                    save(&tr, &row);
                                }
                                if let media::Progress::Pending(work) = media::progress_at(
                                    &tr, ns, serial, &row, device, claim, attempt,
                                )
                                .await?
                                {
                                    return Ok(work.map(|work| (row.operation, work)));
                                }
                                require_drained_at(&tr, ns, serial).await?;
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
                                *step = DeviceRelease::Issued { owner, attempt };
                                write(&tr, &key, &drain)?;
                                DeviceReleaseWork::Release(owner.reservation())
                            }
                            DeviceRelease::Waiting(None) => DeviceReleaseWork::Observe,
                            DeviceRelease::Issued {
                                owner,
                                attempt: saved,
                            } if claim == Some(owner) && saved == attempt => {
                                DeviceReleaseWork::Release(owner.reservation())
                            }
                            // Only this actor knows that its original PR command
                            // returned. A different actor could see the key gone
                            // before the original in-flight command has settled.
                            DeviceRelease::Issued { owner, .. } if claim == Some(owner) => {
                                DeviceReleaseWork::Observe
                            }
                            DeviceRelease::Waiting(Some(_))
                            | DeviceRelease::Issued { .. }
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
                        media::require_sealed_at(&tr, ns, serial, &row).await?;
                        let key = drain_key(ns, serial);
                        let mut drain = load::<Drain>(&tr, &key)
                            .await?
                            .ok_or(CatalogError::OwnerFenced)?;
                        require_drain_identity(&drain, &row)?;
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
                        } else {
                            let verified = drain
                                .steps
                                .values()
                                .filter(|step| matches!(step, DeviceRelease::Verified))
                                .count();
                            row.detail =
                                Some(format!("已核验设备释放 {verified}/{}", drain.steps.len()));
                        }
                        save(&tr, &row);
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
        media::require_sealed_at(&tr, ns, serial, &row).await?;
        require_sealed_drain_at(&tr, ns, serial, &row).await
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
                        media::require_sealed_at(&tr, ns, serial, original).await?;
                        require_sealed_drain_at(&tr, ns, serial, original).await?;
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

fn require_drain_identity(drain: &Drain, row: &LibraryHandoff) -> Result<()> {
    if drain.operation != row.operation || !drain.steps.keys().eq(row.devices.iter()) {
        return Err(CatalogError::Corrupt("整库交还与原排空设备范围不符"));
    }
    Ok(())
}

async fn require_sealed_drain_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    row: &LibraryHandoff,
) -> Result<()> {
    let drain = load::<Drain>(tr, &drain_key(ns, serial))
        .await?
        .ok_or(CatalogError::Incomplete)?;
    require_drain_identity(&drain, row)
}
