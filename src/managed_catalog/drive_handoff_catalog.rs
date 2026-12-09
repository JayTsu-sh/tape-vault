use super::*;
use crate::managed_catalog::drive_read_owner::{self, Phase, recall};

fn activation_key(ns: Uuid, serial: &str) -> Vec<u8> {
    library_prefix(ns, serial, b'4')
}

fn drain_key(ns: Uuid, serial: &str) -> Vec<u8> {
    let mut key = state_key(ns, serial);
    key.push(b'd');
    key
}

#[derive(Clone, Serialize, Deserialize)]
struct Activation {
    release: Uuid,
    devices: Vec<String>,
}

#[derive(Copy, Clone, Serialize, Deserialize)]
enum DeviceRelease {
    Waiting(Option<DriveReadClaim>),
    Issued(DriveReadClaim),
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
    if routing::drive_mode_at(tr, serial).await? && read_at(tr, ns, serial, None).await?.is_some() {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

pub(crate) enum ReleaseWork {
    Release(ReservationKey),
    Observe,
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
        Ok(Some(
            load::<Activation>(&tr, &activation_key(ns, serial))
                .await?
                .ok_or(CatalogError::Corrupt("驱动器级 HA 启用记录缺失"))?
                .devices,
        ))
    }

    /// Called after offline hardware observation, while the legacy release
    /// still prevents every executor from obtaining new authority.
    pub(crate) async fn publish_drive_ha_activation(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        release: Uuid,
        observation: &serde_json::Value,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns =
                            routing::require_expected_active_namespace(&tr, serial, Some(route))
                                .await?;
                        let key = activation_key(ns, serial);
                        if let Some(saved) = load::<Activation>(&tr, &key).await? {
                            return if saved.release == release
                                && routing::drive_mode_at(&tr, serial).await?
                            {
                                Ok(())
                            } else {
                                Err(CatalogError::OwnerFenced)
                            };
                        }
                        let old = read_at(&tr, ns, serial, None)
                            .await?
                            .filter(|old| {
                                old.operation == release
                                    && old.phase == LibraryHandoffPhase::Released
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        require_drained_at(&tr, ns, serial).await?;
                        let fresh = library_observations::canonical_inventory(
                            serial,
                            old.owner_epoch,
                            observation,
                        )?;
                        let (saved, _) =
                            library_observations::observations_at(&tr, ns, serial).await?;
                        let saved = saved.ok_or(CatalogError::Incomplete)?;
                        if fresh["slot_layout"].is_null()
                            || saved["round"] != fresh["round"]
                            || [
                                "slot_layout",
                                "num_of_slots",
                                "num_of_ieslots",
                                "drives",
                                "volumes",
                            ]
                            .iter()
                            .any(|field| saved[*field] != fresh[*field])
                        {
                            return Err(CatalogError::Invalid(
                                "离线库存与原交还轮次的完整库存不符",
                            ));
                        }
                        let mut devices = fresh["drives"]
                            .as_array()
                            .expect("已核验库存")
                            .iter()
                            .map(|drive| drive["serial"].as_str().expect("已核验驱动器").to_owned())
                            .chain(std::iter::once(serial.to_owned()))
                            .collect::<Vec<_>>();
                        devices.sort();
                        if devices != old.devices {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let mut raw = routing::encode_active(route);
                        raw[0] = routing::DRIVE_ROUTE_VERSION;
                        write(&tr, &key, &Activation { release, devices })?;
                        tr.set(&routing::active_key(serial), &raw);
                        // Keep the original immutable release receipt.
                        tr.clear(&state_key(ns, serial));
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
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
                        require_admitting(&tr, ns, serial).await?;
                        let activation = load::<Activation>(&tr, &activation_key(ns, serial))
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        let origin = read_at(&tr, ns, serial, Some(activation.release))
                            .await?
                            .filter(|row| row.phase == LibraryHandoffPhase::Released)
                            .ok_or(CatalogError::Incomplete)?;
                        // The compatibility receipt carries the actual changer key
                        // at admission, or the cutover key when it is still idle.
                        let key = recall::release_claim(&tr, ns, serial).await?.map_or(
                            ReservationKey(origin.release_key),
                            DriveReadClaim::reservation,
                        );
                        let original = LibraryHandoff {
                            operation,
                            phase: LibraryHandoffPhase::Releasing,
                            release_key: key.0,
                            owner_epoch: key.round(),
                            detail: Some("正在排空原设备操作".into()),
                            ..origin
                        };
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
        claim: Option<DriveReadClaim>,
    ) -> Result<Option<(Uuid, ReleaseWork)>> {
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
                                        let record = drive_read_owner::current(
                                            &tr,
                                            &drive_read_owner::owner_key(ns, serial, id),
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
                                ReleaseWork::Release(owner.reservation())
                            }
                            DeviceRelease::Waiting(None) => ReleaseWork::Observe,
                            // Only this actor knows that its original PR command
                            // returned. A different actor could see the key gone
                            // before the original in-flight command has settled.
                            DeviceRelease::Issued(owner) if claim == Some(owner) => {
                                ReleaseWork::Observe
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
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        if routing::drive_mode_at(&tr, serial).await? {
            require_drained_at(&tr, ns, serial).await?;
            let row = read_at(&tr, ns, serial, None)
                .await?
                .ok_or(CatalogError::OwnerFenced)?;
            if row.operation != operation || row.phase != LibraryHandoffPhase::Releasing {
                return Err(CatalogError::OwnerFenced);
            }
        }
        Ok(())
    }
}
