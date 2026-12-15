//! One claim per deposit, with no mechanical gate until a home is available.
use super::*;

#[derive(Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Waiting {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) known: bool,
    pub(in super::super) request: IntakeRequest,
    pub(super) principal: Uuid,
    pub(in super::super) domain: Uuid,
    pub(super) namespace: Uuid,
    pub(super) scope: MoveBatchScope,
    pub(super) layout: Uuid,
    pub(super) source: u16,
    pub(in super::super) generation: Uuid,
    pub(super) placement: [u8; 24],
    pub(super) identity: Uuid,
    pub(super) barcode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) history_revision: Option<Uuid>,
    pub(super) order: u64,
    pub(in super::super) deadline: i64,
    pub(super) phase: ClaimPhase,
}

#[derive(Clone, Copy, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum ClaimPhase {
    WaitingResource,
    Cancelled,
    Expired,
    ClaimEnded,
}

#[derive(Eq, PartialEq)]
pub(crate) enum Admission {
    Task(Box<IntakeTask>),
    Claim(Box<Waiting>),
}

impl Admission {
    pub(crate) fn action(&self) -> &'static str {
        match self {
            Self::Task(task) => task.action(),
            Self::Claim(wait) if wait.request.handoff_generation.is_some() => "move",
            Self::Claim(_) => "intake",
        }
    }
    pub(crate) fn scope(&self) -> &MoveBatchScope {
        match self {
            Self::Task(task) => &task.scope,
            Self::Claim(wait) => &wait.scope,
        }
    }
    pub(crate) fn receipt(&self) -> Value {
        match self {
            Self::Task(task) => task.receipt(),
            Self::Claim(wait) => {
                let serial = &wait.scope.library_serial;
                let id = wait.request.request_id;
                json!({"operation":id,"deposit_generation":wait.generation,"source":wait.source,"target":null,"physical_library":serial,
                    "barcode":wait.barcode,"logical_library":wait.request.logical_library,"queue_order":wait.order,"queue_deadline":wait.deadline,
                    "execution":{"phase":wait.phase},"status_url":format!("/libraries/{serial}/admin/ie-intakes/{id}")})
            }
        }
    }
    pub(crate) fn issuance_scope(&self) -> Option<Value> {
        match self {
            Self::Task(task)=>task.issuance_scope(),
            Self::Claim(wait)=>(!wait.known && wait.phase==ClaimPhase::WaitingResource).then(||json!({
                "library_serial":wait.scope.library_serial,"logical_library":wait.request.logical_library,
                "request_id":wait.request.request_id,"barcode":wait.barcode,"deposit_generation":wait.generation,
                "media_identity":wait.identity
            }))
        }
    }
}

pub(super) fn key(serial: &str, id: Uuid) -> Vec<u8> {
    physical_key(serial, 0x03, id.as_bytes())
}
fn index(serial: &str, address: u16) -> Vec<u8> {
    physical_key(serial, 0x04, &address.to_be_bytes())
}

pub(super) async fn current(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    id: Uuid,
) -> Result<Option<Waiting>> {
    let saved = read::<Waiting>(tr, &key(serial, id)).await?;
    if let Some(wait) = &saved
        && (wait.namespace != ns
            || wait.scope.library_serial != serial
            || wait.request.request_id != id
            || (wait.phase == ClaimPhase::WaitingResource
                && read::<Uuid>(tr, &index(serial, wait.source)).await? != Some(id)))
    {
        return Err(CatalogError::Corrupt("入库等槽记录与原认领不符"));
    }
    Ok(saved)
}

pub(in super::super) async fn require_free(
    tr: &Transaction,
    serial: &str,
    address: u16,
) -> Result<()> {
    if tr.get(&index(serial, address), false).await?.is_some() {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

pub(in super::super) async fn finish(
    tr: &Transaction,
    wait: &mut Waiting,
    phase: ClaimPhase,
) -> Result<()> {
    let serial = wait.scope.library_serial.clone();
    if matches!(phase, ClaimPhase::Expired | ClaimPhase::Cancelled) {
        // A waiter only owns its index. Never quarantine a newer occupant.
        let ns = wait.namespace;
        let source = wait.source;
        let export = export_at_address(tr, &serial, source).await?;
        let deposit = door::deposit_at(tr, &serial, source).await?;
        let layout = layout_at(tr, &serial).await?.map(|l| l.generation);
        let intact = layout
            .is_some_and(|layout| wait.matches_handoff(layout, export.as_ref(), deposit.as_ref()))
            && !wait.identity.is_nil()
            && library_observations::current_ie_generation_at(
                tr,
                ns,
                &serial,
                source,
                Some(&wait.barcode),
            )
            .await?
                == Some(wait.placement)
            && library_observations::current_ie_inventory_at(tr, ns, &serial)
                .await?
                .is_some_and(|inventory| inventory.ie_media.get(&source) == Some(&wait.identity));
        if !intact {
            if let Some(deposit) = deposit.filter(|d| {
                d.generation == wait.generation
                    && wait.request.deposit_generation == Some(d.generation)
            }) {
                door::isolate(tr, &serial, source, deposit.layout).await?;
                door::quarantine_deposit_at(tr, &serial, source, wait.generation).await?;
            } else if let Some(record) = export.filter(|e| {
                e.binding.operation == wait.generation
                    && wait.request.handoff_generation == Some(wait.generation)
                    && matches!(e.phase, SharedExportPhase::AwaitingPickup { .. })
            }) {
                let case = door::isolate(tr, &serial, source, record.binding.layout).await?;
                door::isolate_door_export(tr, &serial, source, case, true, record).await?;
            }
        }
    }
    wait.phase = phase;
    tr.clear(&index(&serial, wait.source));
    write(tr, &key(&serial, wait.request.request_id), wait)
}

pub(in super::super) async fn ordered(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Vec<Waiting>> {
    let mut queue = Vec::new();
    for (k, raw) in read_page(tr, &physical_key(serial, 0x04, &[]), None, 256, false)
        .await?
        .items
    {
        let id = serde_json::from_slice::<Uuid>(&raw)
            .map_err(|_| CatalogError::Corrupt("等槽索引无效"))?;
        let wait = current(tr, ns, serial, id)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if wait.order == 0
            || wait.phase != ClaimPhase::WaitingResource
            || index(serial, wait.source) != k
        {
            return Err(CatalogError::Incomplete);
        }
        queue.push(wait);
    }
    queue.sort_by_key(|wait| wait.order);
    Ok(queue)
}

impl Waiting {
    pub(super) fn matches_task(&self, task: &IntakeTask) -> bool {
        self.request == task.request
            && self.domain == task.domain
            && self.principal == task.principal
            && self.namespace == task.namespace
            && self.scope == task.scope
            && self.layout == task.layout
            && self.source == task.plan.source.address
            && self.generation == task.deposit
            && self.placement == task.placement
            && Some(self.identity) == task.media_identity
            && self.barcode == task.plan.barcode
            && self.history_revision == task.history_revision
            && self.known != task.first_intake
    }
}

pub(super) async fn enqueue(
    tr: &Transaction,
    mut fresh: Box<Waiting>,
    deadline: i64,
) -> Result<Value> {
    let wait = fresh.as_ref();
    let serial = wait.scope.library_serial.clone();
    let serial = serial.as_str();
    let id = wait.request.request_id;
    let ns = wait.namespace;
    let source = wait.source;
    if read_page(tr, &physical_key(serial, 0x04, &[]), None, 256, false)
        .await?
        .items
        .len()
        >= 256
    {
        return Err(CatalogError::PoolBusy);
    }
    if let Some(active) = pending_at(tr, ns, serial).await? {
        if active.plan.source.address == source || active.deposit == wait.generation {
            return Err(CatalogError::PoolBusy);
        }
    } else {
        native_device::require_library_available(tr, ns, serial).await?;
    }
    exclusion::require_available_at(tr, ns, serial).await?;
    if wait.request.handoff_generation.is_none() {
        require_unreserved_barcode_at(tr, serial, &wait.barcode).await?;
    }
    history::check_identity(tr, serial, &wait.barcode, wait.identity, true).await?;
    let counter = physical_key(serial, 0x05, &[]);
    let order = read::<u64>(tr, &counter)
        .await?
        .unwrap_or_default()
        .checked_add(1)
        .ok_or(CatalogError::Incomplete)?;
    write(tr, &counter, &order)?;
    fresh.order = order;
    fresh.deadline = deadline;
    write(tr, &key(serial, id), &fresh)?;
    write(tr, &index(serial, source), &id)?;
    Ok(Admission::Claim(fresh).receipt())
}

impl ManagedCatalog {
    pub(super) async fn request_claim(
        &self,
        route: ActiveLibraryRoute,
        wait: &Waiting,
    ) -> Result<Value> {
        let serial = &wait.scope.library_serial;
        let id = wait.request.request_id;
        let deadline = chrono::Utc::now().timestamp() + 900;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        require_management_domain(&tr, wait.domain).await?;
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        if let Some(saved) = current(&tr, ns, serial, id).await? {
                            if saved.domain != wait.domain
                                || saved.request != wait.request
                                || saved.principal != wait.principal
                                || saved.barcode != wait.barcode
                            {
                                return Err(CatalogError::IdempotencyMismatch);
                            }
                            return Ok(Admission::Claim(Box::new(saved)).receipt());
                        }
                        if let Some(saved) = task_at(&tr, ns, serial, id).await? {
                            if saved.batch.is_none() && wait.matches_task(&saved) {
                                return Ok(saved.receipt());
                            }
                            return Err(CatalogError::IdempotencyMismatch);
                        }
                        require_direct_id(&tr, serial, id).await?;
                        require_free(&tr, serial, wait.source).await?;
                        let Admission::Claim(fresh) = candidate(
                            &tr,
                            ns,
                            serial,
                            wait.domain,
                            wait.principal,
                            &wait.barcode,
                            SourceRequest::Direct(&wait.request),
                        )
                        .await?
                        else {
                            return Err(CatalogError::OwnerFenced);
                        };
                        if *fresh != *wait {
                            return Err(CatalogError::OwnerFenced);
                        }
                        enqueue(&tr, fresh, deadline).await
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn cancel_intake_claim(
        &self,
        route: ActiveLibraryRoute,
        admission: &Admission,
    ) -> Result<Value> {
        let not_waiting = || CatalogError::Invalid("入库已不在等槽阶段，无法取消");
        let Admission::Claim(wait) = admission else {
            return Err(not_waiting());
        };
        let serial = &wait.scope.library_serial;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        require_management_domain(&tr, wait.domain).await?;
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let mut saved = current(&tr, ns, serial, wait.request.request_id)
                            .await?
                            .ok_or_else(not_waiting)?;
                        if saved.principal != wait.principal
                            || saved.domain != wait.domain
                            || saved.request != wait.request
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if saved.phase == ClaimPhase::WaitingResource {
                            handoff::drive::require_admitting(&tr, ns, serial).await?;
                            let phase = if chrono::Utc::now().timestamp() >= saved.deadline {
                                ClaimPhase::Expired
                            } else {
                                ClaimPhase::Cancelled
                            };
                            finish(&tr, &mut saved, phase).await?;
                        }
                        Ok(Admission::Claim(Box::new(saved)).receipt())
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(super) async fn arm_claim(
        &self,
        route: ActiveLibraryRoute,
        serial: &str,
        claim: DeviceClaim,
    ) -> Result<Option<IntakeTask>> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        if tr
                            .get(&native_device::library_gate(ns, serial), false)
                            .await?
                            .is_some()
                        {
                            return Ok(None);
                        }
                        let queue = ordered(&tr, ns, serial).await?;
                        if queue.is_empty() {
                            return Ok(None);
                        }
                        handoff::drive::require_admitting(&tr, ns, serial).await?;
                        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        for mut wait in queue {
                            let id = wait.request.request_id;
                            let k = index(serial, wait.source);
                            require_management_domain(&tr, wait.domain).await?;
                            if chrono::Utc::now().timestamp() >= wait.deadline {
                                finish(&tr, &mut wait, ClaimPhase::Expired).await?;
                                continue;
                            }
                            let task = match candidate(
                                &tr,
                                ns,
                                serial,
                                wait.domain,
                                wait.principal,
                                &wait.barcode,
                                SourceRequest::Direct(&wait.request),
                            )
                            .await
                            {
                                Ok(Admission::Claim(_)) => continue,
                                Ok(Admission::Task(task))
                                    if task.first_intake != wait.known
                                        && task.history_revision == wait.history_revision
                                        && task.layout == wait.layout
                                        && task.placement == wait.placement
                                        && task.media_identity == Some(wait.identity)
                                        && task.plan.source.address == wait.source =>
                                {
                                    task
                                }
                                Err(err)
                                    if matches!(
                                        err.domain(),
                                        CatalogError::PoolBusy
                                            | CatalogError::Incomplete
                                            | CatalogError::OwnerFenced
                                    ) =>
                                {
                                    continue;
                                }
                                Err(err)
                                    if !matches!(
                                        err.domain(),
                                        CatalogError::Invalid(_)
                                            | CatalogError::IntakeLibraryMismatch
                                            | CatalogError::HomeConflict
                                    ) =>
                                {
                                    return Err(err);
                                }
                                _ => {
                                    finish(&tr, &mut wait, ClaimPhase::ClaimEnded).await?;
                                    continue;
                                }
                            };
                            if task.claim != claim
                                || exclusion::current_at(&tr, ns, serial).await?.is_some()
                            {
                                return Ok(None);
                            }
                            native_device::require_library_available(&tr, ns, serial).await?;
                            require_unreserved_storage_at(
                                &tr,
                                serial,
                                task.plan.destination.address,
                            )
                            .await?;
                            if !task.is_return() {
                                require_unreserved_barcode_at(&tr, serial, &task.plan.barcode)
                                    .await?;
                            }
                            if task_at(&tr, ns, serial, id).await?.is_some() {
                                return Err(CatalogError::IdempotencyMismatch);
                            }
                            tr.clear(&k);
                            tr.clear(&key(serial, id));
                            save(&tr, &task)?;
                            return Ok(Some(*task));
                        }
                        Ok(None)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}

pub(in super::super) async fn snapshot(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    address: u16,
) -> Result<Option<Waiting>> {
    let Some(id) = read::<Uuid>(tr, &index(serial, address)).await? else {
        return Ok(None);
    };
    let wait = current(tr, ns, serial, id)
        .await?
        .filter(|w| w.source == address && w.phase == ClaimPhase::WaitingResource)
        .ok_or(CatalogError::Incomplete)?;
    Ok(Some(wait))
}

pub(in super::super) async fn end_on_handoff(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    address: u16,
    generation: Uuid,
) -> Result<()> {
    if let Some(mut wait) = snapshot(tr, ns, serial, address).await? {
        if wait.generation != generation {
            return Err(CatalogError::OwnerFenced);
        }
        finish(tr, &mut wait, ClaimPhase::ClaimEnded).await?;
    }
    Ok(())
}

impl Waiting {
    #[cfg(test)]
    pub(crate) async fn assert_return_handoff_inner(&self, tr: &Transaction, serial: &str) {
        let saved = current(tr, self.namespace, serial, self.request.request_id)
            .await
            .unwrap()
            .unwrap();
        assert!(saved.phase == ClaimPhase::ClaimEnded);
        assert!(
            snapshot(tr, self.namespace, serial, self.source)
                .await
                .unwrap()
                .is_none()
        );
    }

    pub(in super::super) fn matches_handoff(
        &self,
        layout: Uuid,
        export: Option<&ExportRecord>,
        deposit: Option<&door::Deposit>,
    ) -> bool {
        if self.layout != layout {
            return false;
        }
        match (export, deposit) {
            (Some(record), None) => {
                matches!(record.phase, SharedExportPhase::AwaitingPickup { .. })
                    && record.binding.operation == self.generation
                    && self.request.handoff_generation == Some(self.generation)
                    && record.binding.namespace == self.namespace
                    && record.binding.layout == layout
                    && record.binding.logical_library == self.scope.logical_library
                    && record.binding.plan.barcode == self.barcode
                    && record.binding.plan.destination.address == self.source
                    && record.target_placement == Some(self.placement)
                    && record.media_identity == Some(self.identity)
            }
            (None, Some(record)) => {
                self.request.handoff_generation.is_none()
                    && record.generation == self.generation
                    && record.layout == layout
                    && record.barcode == self.barcode
                    && record.placement == self.placement
                    && record.media_identity == Some(self.identity)
            }
            _ => false,
        }
    }

    pub(in super::super) fn involves(&self, old: &str, new: &str, identity: Uuid) -> bool {
        self.identity == identity || self.barcode == old || self.barcode == new
    }
}

#[cfg(test)]
impl ManagedCatalog {
    pub(crate) async fn expire_claim_fixture(&self, ns: Uuid, serial: &str, address: u16) {
        let tr = self.db.create_trx().unwrap();
        let mut wait = snapshot(&tr, ns, serial, address).await.unwrap().unwrap();
        wait.deadline = chrono::Utc::now().timestamp() - 1;
        write(&tr, &key(serial, wait.request.request_id), &wait).unwrap();
        tr.commit().await.unwrap();
    }
}

#[tokio::test]
#[ignore = "需要独立 FDB_TEST_CLUSTER，仅构造等待索引"]
async fn fifo_uses_durable_order_and_ends_only_the_frozen_deposit() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let tr = catalog.db.create_trx().unwrap();
    let ns = Uuid::new_v4();
    let serial = "FIFO";
    let generation = Uuid::new_v4();
    for (source, order) in [(101, 3), (102, 2), (103, 1)] {
        let id = Uuid::new_v4();
        let wait = Waiting {
            known: false,
            request: IntakeRequest {
                version: None,
                management_domain: None,
                source_proofs: None,
                request_id: id,
                logical_library: None,
                physical_library: Some(serial.into()),
                deposit_generation: Some(generation),
                handoff_generation: None,
            },
            scope: MoveBatchScope {
                library_serial: serial.into(),
                logical_library: None,
            },
            namespace: ns,
            source,
            order,
            generation,
            principal: Uuid::new_v4(),
            domain: Uuid::new_v4(),
            layout: Uuid::new_v4(),
            placement: [1; 24],
            identity: Uuid::new_v4(),
            barcode: format!("T{source}L8"),
            history_revision: None,
            deadline: 100,
            phase: ClaimPhase::WaitingResource,
        };
        write(&tr, &key(serial, id), &wait).unwrap();
        write(&tr, &index(serial, source), &id).unwrap();
    }
    let queue = ordered(&tr, ns, serial).await.unwrap();
    assert_eq!(
        queue.iter().map(|w| w.source).collect::<Vec<_>>(),
        [103, 102, 101]
    );
    let id = queue[1].request.request_id;
    assert!(
        end_on_handoff(&tr, ns, serial, 102, Uuid::new_v4())
            .await
            .is_err()
    );
    assert!(require_free(&tr, serial, 102).await.is_err());
    end_on_handoff(&tr, ns, serial, 102, generation)
        .await
        .unwrap();
    require_free(&tr, serial, 102).await.unwrap();
    assert!(current(&tr, ns, serial, id).await.unwrap().unwrap().phase == ClaimPhase::ClaimEnded);
    assert_eq!(ordered(&tr, ns, serial).await.unwrap().len(), 2);
}

#[tokio::test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
async fn mismatched_claim_ends_and_next_inbound_stays_visible_until_unlock() {
    use crate::changer::commands::MediumChanger;
    use crate::managed_catalog::MoveLocation;
    use crate::scsi::sim::{SimCartridge, SimLibrary};
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, domain, ns, route, claim) =
        super::super::tests::new_physical_library(&catalog).await;
    let principal = Uuid::new_v4();
    let library = SimLibrary::new(1, 3, 3);
    let device = library.changer_as(1);
    let mut changer = MediumChanger::new(&device);
    let map = changer.load_address_map().unwrap().clone();
    let layout = SharedIeLayout {
        robot_only: false,
        generation: Uuid::new_v4(),
        slots: (map.ie_start..map.ie_start + 3).collect(),
    };
    let tr = catalog.db.create_trx().unwrap();
    install_layout_at(&tr, &serial, &layout).await.unwrap();
    let mut ids = Vec::new();
    let mut placements = BTreeMap::new();
    library.set_ie_station_open(true).unwrap();
    // The first deposit was queued before its home library became known.
    for n in 0..3u16 {
        let source = map.ie_start + n;
        let home = map.storage_start + n;
        let barcode = format!("FIFO0{n}L8");
        let cartridge = SimCartridge::blank(&barcode, 1 << 20);
        if n == 2 {
            library.set_ie_station_open(false).unwrap();
            library.insert_cartridge(cartridge, usize::from(n)).unwrap();
            changer.move_medium_once(home, source).unwrap();
        } else {
            library.insert_into_ie(cartridge, usize::from(n)).unwrap();
        }
        let generation = Uuid::new_v4();
        let id = Uuid::new_v4();
        ids.push((id, generation));
        let placement = device.ie_slot_generation(source).unwrap();
        let identity = device.element_media_identity(source).unwrap();
        placements.insert(source, placement);
        let export = SharedExport {
            namespace: ns,
            operation: generation,
            principal,
            logical_library: (n == 0).then(Uuid::new_v4),
            layout: layout.generation,
            plan: MovePlan {
                version: 1,
                barcode: barcode.clone(),
                captured_at: crate::ltfs::label::ltfs_time_now(),
                map: map.clone(),
                source: MoveLocation {
                    address: home,
                    kind: MoveLocationKind::Storage,
                    drive_serial: None,
                },
                destination: MoveLocation {
                    address: source,
                    kind: MoveLocationKind::ImportExport,
                    drive_serial: None,
                },
                home_address: Some(home),
            },
        };
        history::record(&tr, &serial, &export).await.unwrap();
        let returning = n == 2;
        if returning {
            let record = ExportRecord {
                binding: export,
                awaiting_pickup_since_millis: None,
                phase: SharedExportPhase::AwaitingPickup {
                    command: Uuid::new_v4(),
                },
                station_continuity: None,
                source_placement: None,
                target_placement: Some(placement),
                media_identity: Some(identity),
            };
            for k in record.held_keys(&serial) {
                tr.set(&k, generation.as_bytes());
            }
            save_export(&tr, &serial, &record).unwrap();
        } else {
            write(
                &tr,
                &door::deposit_key(&serial, source),
                &door::Deposit {
                    generation,
                    layout: layout.generation,
                    barcode: barcode.clone(),
                    placement,
                    quarantined: false,
                    media_identity: Some(identity),
                },
            )
            .unwrap();
        }
        let wait = Waiting {
            known: n != 0,
            request: IntakeRequest {
                version: None,
                management_domain: None,
                source_proofs: None,
                request_id: id,
                logical_library: None,
                physical_library: Some(serial.clone()),
                deposit_generation: (!returning).then_some(generation),
                handoff_generation: returning.then_some(generation),
            },
            scope: MoveBatchScope {
                library_serial: serial.clone(),
                logical_library: None,
            },
            namespace: ns,
            source,
            order: u64::from(n) + 1,
            generation,
            principal,
            domain,
            layout: layout.generation,
            placement,
            identity,
            barcode,
            history_revision: None,
            deadline: chrono::Utc::now().timestamp() + 900,
            phase: ClaimPhase::WaitingResource,
        };
        write(&tr, &key(&serial, id), &wait).unwrap();
        write(&tr, &index(&serial, source), &id).unwrap();
    }
    tr.commit().await.unwrap();
    let sample = || {
        let mut robot = MediumChanger::new(&device);
        robot.load_address_map().unwrap();
        let volumes:Vec<_>=robot.read_all_status().unwrap().into_iter().filter(|row|row.full).map(|row|json!({
            "barcode":row.volume_tag,"address":row.address,"element_type":row.element_type as u8,"media_identity":device.element_media_identity(row.address),
            "medium_type":row.medium_type,"source_address":row.source_address,"home_slot":null
        })).collect();
        json!({"num_of_slots":3,"num_of_ieslots":3,"scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001","library_serial":serial,
            "owner":claim.node,"round":claim.round,"observed_at":crate::ltfs::label::ltfs_time_now(),
            "slot_layout":{"storage_start":map.storage_start,"ie_start":map.ie_start},"move_map":map,
            "volumes":volumes,"drives":[{"serial":"SIMDRV0000","address":map.dt_start,"barcode":null}]})
    };
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &sample(), Some(&placements))
        .await
        .unwrap();
    for phase in [ClaimPhase::Cancelled, ClaimPhase::Expired] {
        for missing in [false, true] {
            let tr = catalog.db.create_trx().unwrap();
            let source = map.ie_start + 1;
            let mut wait = snapshot(&tr, ns, &serial, source).await.unwrap().unwrap();
            if missing {
                library_observations::invalidate_element_placements(&tr, ns, &serial);
            }
            finish(&tr, &mut wait, phase).await.unwrap();
            require_free(&tr, &serial, source).await.unwrap();
            let original = door::deposit_at(&tr, &serial, source)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(original.generation, wait.generation);
            assert_eq!(original.quarantined, missing);
        }
    }
    let tr = catalog.db.create_trx().unwrap();
    library_observations::invalidate_element_placements(&tr, ns, &serial);
    tr.commit().await.unwrap();
    assert!(
        catalog
            .ie_intake_work(route, &serial, claim)
            .await
            .unwrap()
            .is_none()
    );
    let tr = catalog.db.create_trx().unwrap();
    for &(id, _) in &ids[1..] {
        assert!(matches!(
            current(&tr, ns, &serial, id).await.unwrap().unwrap().phase,
            ClaimPhase::WaitingResource
        ));
    }
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &sample(), Some(&placements))
        .await
        .unwrap();
    for (n, &(operation, generation)) in ids.iter().enumerate().skip(1) {
        let work = async || {
            catalog
                .ie_intake_work(route, &serial, claim)
                .await
                .unwrap()
                .unwrap()
        };
        let task = work().await;
        assert_eq!(task.request.request_id, operation);
        let tr = catalog.db.create_trx().unwrap();
        assert!(
            current(&tr, ns, &serial, ids[0].0)
                .await
                .unwrap()
                .unwrap()
                .phase
                == ClaimPhase::ClaimEnded
        );
        require_free(&tr, &serial, map.ie_start).await.unwrap();
        let source = task.plan.source.address;
        let home = task.plan.destination.address;
        let station = library.lock_ie_station().unwrap();
        let before = SharedIeObservation::capture(&device, source, home).unwrap();
        assert!(
            catalog
                .begin_ie_intake_move(route, claim, &task, &before, Uuid::new_v4())
                .await
                .unwrap()
        );
        changer.move_medium_once(source, home).unwrap();
        let observed = SharedIeObservation::capture(&device, source, home).unwrap();
        catalog
            .update_ie_intake(
                route,
                claim,
                &work().await,
                IntakeProof::Position {
                    observed: &observed,
                    inventory: &sample(),
                    storage: Some(&placements),
                },
            )
            .await
            .unwrap();
        let view = async || {
            catalog
                .shared_ie_physical_view(&serial, route, domain)
                .await
                .unwrap()["slots"][n]["reservation"]
                .clone()
        };
        let row = view().await;
        assert_eq!(row["state"], "unlocking");
        let tr = catalog.db.create_trx().unwrap();
        let mut active = pending_at(&tr, ns, &serial).await.unwrap().unwrap();
        let owner = Uuid::new_v4();
        let other = logical_ie_status_at(&tr, ns, &serial, owner, &Value::Null)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            other["slots"][n],
            json!({"address":active.plan.source.address,"state":"reserved"})
        );
        active.scope.logical_library = Some(owner);
        write(&tr, &native_device::library_gate(ns, &serial), &active).unwrap();
        write(&tr, &task_key(&serial, operation), &active).unwrap();
        let own = logical_ie_status_at(&tr, ns, &serial, owner, &Value::Null)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(own["slots"][n]["state"], "unlocking");
        assert_eq!(own["slots"][n]["move_operation"], json!(operation));
        assert!(own["slots"][n]["cleanup"].is_null());
        // In this uncommitted view the lock must be released without arrival.
        let IntakePhase::Unlocking { lock, .. } = active.phase else {
            panic!("expected locked station")
        };
        active.phase = IntakePhase::Unlocking {
            lock,
            arrived: false,
        };
        active.refusal = Some(CleanupReason::OriginalOwnerChanged);
        for (cancel, reason) in [(false, "source_owner_changed"), (true, "cancel_requested")] {
            active.cancel_requested = cancel;
            write(&tr, &native_device::library_gate(ns, &serial), &active).unwrap();
            write(&tr, &task_key(&serial, operation), &active).unwrap();
            let own = logical_ie_status_at(&tr, ns, &serial, owner, &Value::Null)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                own["slots"][n]["cleanup"],
                json!({"operation":operation,"state":"unlocking","reason":reason})
            );
            assert_eq!(own["slots"][n]["reason"], reason);
            assert_eq!(active.receipt()["reason"], reason);
            let other = logical_ie_status_at(&tr, ns, &serial, Uuid::new_v4(), &Value::Null)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                other["slots"][n],
                json!({"address":source,"state":"reserved"})
            );
        }
        drop(tr);
        assert_eq!(row["move_operation"], json!(operation));
        assert_eq!(
            row[if n == 2 {
                "handoff_generation"
            } else {
                "generation"
            }],
            json!(generation)
        );
        drop(station);
        catalog
            .update_ie_intake(
                route,
                claim,
                &work().await,
                IntakeProof::Released(IeLockState::Released(observed.continuity.unwrap())),
            )
            .await
            .unwrap();
        assert!(view().await.is_null());
    }
}
