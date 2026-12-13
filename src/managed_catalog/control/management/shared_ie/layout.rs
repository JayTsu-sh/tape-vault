use super::*;
use crate::daemon::executor::OfflineSharedIeInventory;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SharedIeLayoutIntent {
    version: u8,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    robot_only: bool,
    operation: Uuid,
    release: Uuid,
    expected_generation: Option<Uuid>,
    slots: Vec<LayoutSlot>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    exclusive_restore: BTreeMap<u16, Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history_manifest: Option<Vec<history::HistoryEntry>>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct LayoutSlot {
    address: u16,
    station: String,
    logical_libraries: Vec<Uuid>,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct IntentRecord {
    namespace: Uuid,
    principal: Uuid,
    request: SharedIeLayoutIntent,
}

pub(crate) struct SharedIeLayoutApplication {
    original: IntentRecord,
    pub(crate) addresses: BTreeSet<u16>,
    pub(crate) receipt: Option<Value>,
}

impl SharedIeLayoutApplication {
    pub(crate) fn robot_only(&self) -> bool {
        self.original.request.robot_only
    }

    pub(crate) fn principal(&self) -> Uuid {
        self.original.principal
    }

    pub(crate) fn release(&self) -> Uuid {
        self.original.request.release
    }
}

fn intent_library_key(operation: Uuid) -> Vec<u8> {
    [
        PREFIX,
        b"shared-ie/layout-operation/1/",
        operation.as_bytes(),
    ]
    .concat()
}

async fn original_intent(
    tr: &Transaction,
    serial: &str,
    namespace: Uuid,
    operation: Uuid,
) -> Result<IntentRecord> {
    let library: Option<String> = read(tr, &intent_library_key(operation)).await?;
    if library.as_deref() != Some(serial) {
        return Err(CatalogError::Invalid("共享 I/E 布局原申请与物理库不符"));
    }
    let original: IntentRecord = read(tr, &physical_key(serial, b'i', operation.as_bytes()))
        .await?
        .ok_or(CatalogError::Invalid("缺少共享 I/E 布局原申请"))?;
    if original.namespace != namespace
        || original.request.operation != operation
        || original.principal.is_nil()
    {
        return Err(CatalogError::OwnerFenced);
    }
    let mut normalized = original.request.clone();
    if normalized.normalize().is_err() || normalized != original.request {
        return Err(CatalogError::Corrupt("共享 I/E 布局申请无效"));
    }
    Ok(original)
}

async fn layout_for_application(
    tr: &Transaction,
    serial: &str,
    intent: &SharedIeLayoutIntent,
) -> Result<Option<SharedIeLayout>> {
    let current = layout_at(tr, serial).await?;
    if current.as_ref().map(|layout| layout.generation) != intent.expected_generation {
        return Err(CatalogError::Invalid("共享 I/E 布局代次已改变"));
    }
    let removed = current
        .iter()
        .flat_map(|layout| layout.slots.keys().copied())
        .filter(|address| {
            current
                .as_ref()
                .is_some_and(|layout| !layout.slots[address].libraries.is_empty())
        })
        .filter(|address| !intent.slots.iter().any(|slot| slot.address == *address))
        .collect::<BTreeSet<_>>();
    if !removed
        .iter()
        .copied()
        .eq(intent.exclusive_restore.keys().copied())
    {
        return Err(CatalogError::Invalid(
            "撤出共享布局的槽必须指定原子独占恢复范围",
        ));
    }
    Ok(current)
}

impl SharedIeLayoutIntent {
    pub(crate) fn normalize(&mut self) -> Result<()> {
        if self.version != 1
            || self.operation.is_nil()
            || self.release.is_nil()
            || self.release == self.operation
            || self.exclusive_restore.len() > 256
            || self.exclusive_restore.values().any(Uuid::is_nil)
            || self.slots.is_empty()
                && self.exclusive_restore.is_empty()
                && self.expected_generation.is_none()
            || self
                .expected_generation
                .is_some_and(|id| id.is_nil() || id == self.operation)
        {
            return Err(CatalogError::Invalid("共享 I/E 布局请求身份无效"));
        }
        if let Some(history) = &mut self.history_manifest {
            history::normalize_manifest(history)?;
        }
        self.slots.sort_unstable_by_key(|slot| slot.address);
        for slot in &mut self.slots {
            slot.logical_libraries.sort_unstable();
            if slot
                .logical_libraries
                .windows(2)
                .any(|pair| pair[0] == pair[1])
            {
                return Err(CatalogError::Invalid("共享 I/E 逻辑带库重复"));
            }
        }
        if self
            .slots
            .windows(2)
            .any(|pair| pair[0].address == pair[1].address)
            || !self.layout().valid()
        {
            return Err(CatalogError::Invalid("共享 I/E 布局请求无效"));
        }
        Ok(())
    }

    fn layout(&self) -> SharedIeLayout {
        SharedIeLayout {
            generation: self.operation,
            robot_only: self.robot_only,
            slots: self
                .slots
                .iter()
                .map(|slot| {
                    (
                        slot.address,
                        SharedIeSlot {
                            station: slot.station.clone(),
                            libraries: slot.logical_libraries.iter().copied().collect(),
                        },
                    )
                })
                .collect(),
        }
    }
}

impl ManagedCatalog {
    /// Record management intent. Publishing the layout needs verified offline inventory.
    pub(crate) async fn prepare_shared_ie_layout(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        domain: Uuid,
        principal: Uuid,
        mut request: SharedIeLayoutIntent,
    ) -> Result<Option<Value>> {
        validate_physical_serial(serial)?;
        if principal.is_nil() {
            return Err(CatalogError::Invalid("共享 I/E 操作者身份无效"));
        }
        request.normalize()?;
        self.db.run(|tr, _| {
            let request = &request;
            async move {
                requests::retry_result(async {
                    require_management_domain(&tr, domain).await?;
                    let namespace = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                    let library_key = intent_library_key(request.operation);
                    let original_library: Option<String> = read(&tr, &library_key).await?;
                    if original_library.as_deref().is_some_and(|original| original != serial) {
                        return Ok(None);
                    }
                    let key = physical_key(serial, b'i', request.operation.as_bytes());
                    let proposed = IntentRecord { namespace, principal, request: request.clone() };
                    let original: Option<IntentRecord> = read(&tr, &key).await?;
                    if let Some(original) = original {
                        if original != proposed {
                            return Ok(None);
                        }
                    } else {
                        if let Err(error) = layout_for_application(&tr, serial, request).await {
                            return match error.domain() {
                                CatalogError::Invalid(_) => Ok(None),
                                _ => Err(error),
                            };
                        }
                        write(&tr, &key, &proposed)?;
                    }
                    if original_library.is_none() {
                        write(&tr, &library_key, &serial)?;
                    }
                    Ok(Some(json!({"version":1,"management_domain":domain,"library_serial":serial,
                        "namespace":namespace,"operation":request.operation,"release":request.release,
                        "status":"awaiting_offline_inventory"})))
                }.await.map_err(notifications::atomic_error))
            }
        }).await?
    }

    pub(crate) async fn shared_ie_layout_application(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        domain: Uuid,
        operation: Uuid,
    ) -> Result<SharedIeLayoutApplication> {
        let tr = self.db.create_trx()?;
        require_management_domain(&tr, domain).await?;
        let namespace = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        let original = original_intent(&tr, serial, namespace, operation).await?;
        let receipt = read(&tr, &physical_key(serial, b'k', operation.as_bytes())).await?;
        let mut addresses = BTreeSet::new();
        if receipt.is_none() {
            if let Some(current) = layout_for_application(&tr, serial, &original.request).await? {
                addresses.extend(current.slots.into_keys());
            }
            addresses.extend(original.request.slots.iter().map(|slot| slot.address));
        }
        Ok(SharedIeLayoutApplication {
            original,
            addresses,
            receipt,
        })
    }

    pub(crate) async fn publish_shared_ie_layout(
        &self,
        route: ActiveLibraryRoute,
        domain: Uuid,
        application: &SharedIeLayoutApplication,
        proof: &OfflineSharedIeInventory,
    ) -> Result<Value> {
        let release = proof.release();
        if proof.addresses() != &application.addresses {
            return Err(CatalogError::Incomplete);
        }
        let serial = release.library_serial.as_str();
        let intent = &application.original.request;
        self.db.run(|tr, _| async move {
            requests::retry_result(async {
                require_management_domain(&tr, domain).await?;
                let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                if original_intent(&tr, serial, ns, intent.operation).await? != application.original {
                    return Err(CatalogError::OwnerFenced);
                }
                let key = physical_key(serial, b'k', intent.operation.as_bytes());
                if let Some(receipt) = read(&tr, &key).await? {
                    return Ok(receipt);
                }
                if release.operation != intent.release || release.phase != handoff::LibraryHandoffPhase::Released
                    || handoff::read_at(&tr, ns, serial, None).await?.as_ref() != Some(release)
                {
                    return Err(CatalogError::OwnerFenced);
                }
                if let Some(previous)=layout_for_application(&tr, serial, intent).await? {
                    for address in previous.slots.keys() {
                        if door::quarantine_case_at(&tr,serial,*address).await?.is_some() {return Err(CatalogError::PoolBusy);}
                    }
                }
                handoff::require_drained_at(&tr, ns, serial).await?;
                if !blocking_exports_at(&tr, serial).await?.is_empty()
                    || !blocking_deposits_at(&tr, serial).await?.is_empty()
                {
                    return Err(CatalogError::PoolBusy);
                }
                logical_libraries::require_shared_ie_original_layout(&tr, ns, serial, proof.geometry()).await?;
                let layout = intent.layout();
                let partitioned=logical_libraries::logical_business_enabled_at(&tr,serial).await?;
                if layout.slots.values().any(|slot|slot.libraries.is_empty()==partitioned) || !partitioned && !intent.exclusive_restore.is_empty() {
                    return Err(CatalogError::Invalid("共享槽的逻辑库授权与物理库划分状态不符"));
                }
                let libraries: BTreeSet<_> = layout.slots.values().flat_map(|slot| slot.libraries.iter().copied()).collect();
                for library in libraries {
                    logical_libraries::require_library_at(&tr, ns, serial, library).await?;
                }
                logical_libraries::transfer_ie_slots_to_shared(&tr, ns, serial, layout.slots.keys().copied()).await?;
                logical_libraries::restore_exclusive_ie_slots(&tr, ns, serial, &intent.exclusive_restore).await?;
                history::migrate(&tr,ns,serial,proof.map(),proof.elements()).await?;
                if let Some(entries) = &intent.history_manifest {
                    history::publish_coverage(&tr, ns, serial, intent.operation, proof, entries).await?;
                }
                routing::mark_shared_ie_route(&tr, serial).await?;
                write(&tr, &physical_key(serial, b'l', &[]), &layout)?;
                let receipt = json!({"version":1,"management_domain":domain,"library_serial":serial,
                    "namespace":ns,"operation":intent.operation,"release":intent.release,
                    "layout_generation":layout.generation,"robot_only":layout.robot_only,"dynamic_storage":true,"status":"applied"});
                write(&tr, &key, &receipt)?;
                Ok(receipt)
            }.await.map_err(notifications::atomic_error))
        }).await?
    }
}
