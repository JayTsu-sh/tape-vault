//! One claim per deposit, with no mechanical gate until a home is available.
use super::*;

#[derive(Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct OriginalAssignment {
    pub(super) value: Option<Value>,
}

#[derive(Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Waiting {
    // Missing means a legacy claim without assignment evidence. A present
    // wrapper with value: null explicitly proves an unassigned medium.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) assignment: Option<OriginalAssignment>,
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
            && library_observations::current_ie_placement_matches(
                tr,
                ns,
                &serial,
                source,
                &wait.barcode,
                wait.placement,
                wait.identity,
            )
            .await?;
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

async fn indexed_wait(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    key: &[u8],
    raw: &[u8],
) -> Result<Waiting> {
    let id =
        serde_json::from_slice::<Uuid>(raw).map_err(|_| CatalogError::Corrupt("等槽索引无效"))?;
    let wait = current(tr, ns, serial, id)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if wait.order == 0
        || wait.phase != ClaimPhase::WaitingResource
        || index(serial, wait.source) != key
    {
        return Err(CatalogError::Incomplete);
    }
    Ok(wait)
}

pub(in super::super) async fn expire_row(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    domain: Uuid,
    now: i64,
    key: &[u8],
    raw: &[u8],
) -> Result<()> {
    let mut wait = indexed_wait(tr, ns, serial, key, raw).await?;
    if wait.domain != domain {
        return Err(CatalogError::Corrupt("入库等待项的管理域不符"));
    }
    if now >= wait.deadline {
        if task_at(tr, ns, serial, wait.request.request_id)
            .await?
            .is_some()
        {
            return Err(CatalogError::Corrupt("入库等待项已有原设备任务"));
        }
        finish(tr, &mut wait, ClaimPhase::Expired).await?;
    }
    Ok(())
}

pub(in super::super) async fn ordered(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Vec<Waiting>> {
    read_waits(tr, ns, serial, false).await
}

async fn schedulable(tr: &Transaction, ns: Uuid, serial: &str) -> Result<Vec<Waiting>> {
    read_waits(tr, ns, serial, true).await
}

async fn read_waits(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    scheduling: bool,
) -> Result<Vec<Waiting>> {
    let prefix = physical_key(serial, 0x04, &[]);
    let rows = if scheduling {
        scheduling_rows(tr, &prefix, 256).await?
    } else {
        let page = read_page(tr, &prefix, None, 256, false).await?;
        if page.next.is_some() {
            return Err(CatalogError::Corrupt("入库等待队列超过上限"));
        }
        page.items
    };
    let domain = if scheduling && !rows.is_empty() {
        let raw = tr
            .get(&management_domain_key(), false)
            .await?
            .ok_or(CatalogError::Invalid("缺少共享 I/E 管理域"))?;
        let domain = uuid_from(&raw)?;
        if domain.is_nil() {
            return Err(CatalogError::Corrupt("共享 I/E 管理域 UUID 无效"));
        }
        Some(domain)
    } else {
        None
    };
    let mut queue = Vec::new();
    let candidates = futures_util::future::join_all(
        rows.iter()
            .map(|(key, raw)| indexed_wait(tr, ns, serial, key, raw)),
    )
    .await;
    for candidate in candidates {
        match candidate {
            Ok(wait) if domain.is_some_and(|id| id != wait.domain) => {
                log::warn!("带库 {serial} 保留管理域不符的入库等待项");
            }
            Ok(wait) => queue.push(wait),
            Err(error)
                if scheduling
                    && matches!(
                        error.domain(),
                        CatalogError::Corrupt(_) | CatalogError::Incomplete
                    ) =>
            {
                log::warn!("带库 {serial} 保留异常入库等待项：{error}");
            }
            Err(error) => return Err(error),
        }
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
            && self
                .assignment
                .as_ref()
                .is_some_and(|original| original.value == task.assignment)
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
    batches::require_batch_return_source_free(tr, ns, serial, wait.domain, source).await?;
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
                            &library_observations::MoveInventory::new(&tr, ns, serial),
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
                        let queue = schedulable(&tr, ns, serial).await?;
                        if queue.is_empty() {
                            return Ok(None);
                        }
                        handoff::drive::require_admitting(&tr, ns, serial).await?;
                        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        // Only queue/receipt and source quarantine records change
                        // before arming. MoveInventory rechecks freshness per use.
                        let inventory = library_observations::MoveInventory::new(&tr, ns, serial);
                        for mut wait in queue {
                            let id = wait.request.request_id;
                            let k = index(serial, wait.source);
                            if chrono::Utc::now().timestamp() >= wait.deadline {
                                finish(&tr, &mut wait, ClaimPhase::Expired).await?;
                                continue;
                            }
                            if wait.assignment.is_none() {
                                finish(&tr, &mut wait, ClaimPhase::ClaimEnded).await?;
                                continue;
                            }
                            let task = match candidate(
                                &inventory,
                                wait.domain,
                                wait.principal,
                                &wait.barcode,
                                SourceRequest::Direct(&wait.request),
                            )
                            .await
                            {
                                Ok(Admission::Claim(fresh))
                                    if fresh.assignment == wait.assignment =>
                                {
                                    continue;
                                }
                                Ok(Admission::Task(task)) if wait.matches_task(&task) => task,
                                Err(err) if keep_waiting(&err) => continue,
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
            assignment: None,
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
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn intake_expiry_pages_wrap_at_full_capacity() {
    use super::super::tests::new_physical_library;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, domain, ns, route, claim) = new_physical_library(&catalog).await;
    let tr = catalog.db.create_trx().unwrap();
    let mut ids = Vec::new();
    let now = chrono::Utc::now().timestamp();
    for source in 101..357 {
        let id = Uuid::new_v4();
        let generation = Uuid::new_v4();
        let wait = Waiting {
            assignment: None,
            known: false,
            request: IntakeRequest {
                version: None,
                management_domain: None,
                source_proofs: None,
                request_id: id,
                logical_library: None,
                physical_library: Some(serial.clone()),
                deposit_generation: Some(generation),
                handoff_generation: None,
            },
            scope: MoveBatchScope {
                library_serial: serial.clone(),
                logical_library: None,
            },
            namespace: ns,
            source,
            order: u64::from(source - 100),
            generation,
            principal: Uuid::new_v4(),
            domain,
            layout: Uuid::new_v4(),
            placement: [1; 24],
            identity: Uuid::new_v4(),
            barcode: format!("T{source}L8"),
            history_revision: None,
            deadline: if source >= 341 { now - 1 } else { now + 900 },
            phase: ClaimPhase::WaitingResource,
        };
        write(&tr, &key(&serial, id), &wait).unwrap();
        write(&tr, &index(&serial, source), &id).unwrap();
        ids.push(id);
    }
    let bad_claim = index(&serial, 357);
    let bad_batch = physical_key(&serial, b'q', &1u64.to_be_bytes());
    tr.set(&bad_claim, b"invalid claim index");
    tr.set(&bad_batch, b"invalid batch index");
    tr.commit().await.unwrap();
    let mut cursor = None;
    assert_eq!(
        catalog
            .expire_ie_waiters(route, &serial, claim, domain, false, None)
            .await
            .unwrap(),
        (None, 1)
    );
    for _ in 0..15 {
        let (next, skipped) = catalog
            .expire_ie_waiters(route, &serial, claim, domain, true, cursor.as_deref())
            .await
            .unwrap();
        assert!(next.is_some());
        assert_eq!(skipped, 0);
        cursor = next;
    }
    let tr = catalog.db.create_trx().unwrap();
    assert_eq!(
        read_page(&tr, &physical_key(&serial, 0x04, &[]), None, 258, false)
            .await
            .unwrap()
            .items
            .len(),
        257
    );
    drop(tr);
    let (next, skipped) = catalog
        .expire_ie_waiters(route, &serial, claim, domain, true, cursor.as_deref())
        .await
        .unwrap();
    assert!(next.is_some());
    assert_eq!(skipped, 0);
    assert_eq!(
        catalog
            .expire_ie_waiters(route, &serial, claim, domain, true, next.as_deref())
            .await
            .unwrap(),
        (None, 1)
    );
    cursor = None;
    let tr = catalog.db.create_trx().unwrap();
    assert_eq!(
        read_page(&tr, &physical_key(&serial, 0x04, &[]), None, 258, false)
            .await
            .unwrap()
            .items
            .len(),
        241
    );
    for (i, id) in ids.iter().enumerate() {
        let mut wait = current(&tr, ns, &serial, *id).await.unwrap().unwrap();
        if i < 240 {
            assert!(wait.phase == ClaimPhase::WaitingResource);
            wait.deadline = now - 1;
            write(&tr, &key(&serial, *id), &wait).unwrap();
        } else {
            assert!(wait.phase == ClaimPhase::Expired);
        }
    }
    tr.commit().await.unwrap();
    for _ in 0..15 {
        let (next, skipped) = catalog
            .expire_ie_waiters(route, &serial, claim, domain, true, cursor.as_deref())
            .await
            .unwrap();
        assert!(next.is_some());
        assert_eq!(skipped, 0);
        cursor = next;
    }
    assert_eq!(
        catalog
            .expire_ie_waiters(route, &serial, claim, domain, true, cursor.as_deref())
            .await
            .unwrap(),
        (None, 1)
    );
    let tr = catalog.db.create_trx().unwrap();
    let page = read_page(&tr, &physical_key(&serial, 0x04, &[]), None, 2, false)
        .await
        .unwrap();
    assert_eq!(
        page.items,
        vec![(bad_claim, b"invalid claim index".to_vec())]
    );
    assert_eq!(
        tr.get(&bad_batch, false).await.unwrap().as_deref(),
        Some(b"invalid batch index".as_slice())
    );
    for id in ids {
        assert!(current(&tr, ns, &serial, id).await.unwrap().unwrap().phase == ClaimPhase::Expired);
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn ready_intake_survives_corrupt_and_foreign_waiting_indexes() {
    use super::super::tests::new_physical_library;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, domain, ns, route, claim) = new_physical_library(&catalog).await;
    let principal = Uuid::new_v4();
    let barcode = "IE001L8";
    let deposit = door::Deposit {
        generation: Uuid::new_v4(),
        layout: Uuid::new_v4(),
        barcode: barcode.into(),
        placement: [7; 24],
        quarantined: false,
        media_identity: Some(Uuid::new_v4()),
    };
    let map = ElementAddressMap {
        transport_start: 0,
        transport_count: 1,
        storage_start: 1001,
        storage_count: 4,
        ie_start: 101,
        ie_count: 1,
        dt_start: 1,
        dt_count: 1,
    };
    let tr = catalog.db.create_trx().unwrap();
    write(&tr, &door::deposit_key(&serial, 101), &deposit).unwrap();
    write(
        &tr,
        &physical_key(&serial, b'l', &[]),
        &SharedIeLayout {
            robot_only: false,
            generation: deposit.layout,
            slots: BTreeSet::from([101]),
        },
    )
    .unwrap();
    history::record(
        &tr,
        &serial,
        &SharedExport {
            namespace: ns,
            operation: Uuid::new_v4(),
            principal,
            logical_library: None,
            layout: deposit.layout,
            plan: MovePlan {
                version: 1,
                barcode: barcode.into(),
                captured_at: chrono::Utc::now().to_rfc3339(),
                map: map.clone(),
                source: MoveLocation {
                    address: 1001,
                    kind: MoveLocationKind::Storage,
                    drive_serial: None,
                },
                destination: MoveLocation {
                    address: 101,
                    kind: MoveLocationKind::ImportExport,
                    drive_serial: None,
                },
                home_address: Some(1001),
            },
        },
    )
    .await
    .unwrap();
    tr.commit().await.unwrap();
    let mut inventory = json!({
        "library_serial":serial,"owner":claim.node,"round":claim.round,
        "observed_at":chrono::Utc::now().to_rfc3339(),
        "scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001",
        "num_of_slots":map.storage_count,"num_of_ieslots":map.ie_count,
        "slot_layout":{"storage_start":map.storage_start,"ie_start":map.ie_start},"move_map":map,
        "unavailable_storage":[1001,1002,1003,1004],
        "volumes":[{"barcode":barcode,"address":101,"element_type":3,"medium_type":1,
            "source_address":null,"home_slot":null,"media_identity":deposit.media_identity}],
        "drives":[{"serial":format!("DRV-{serial}"),"address":1,"barcode":null}]
    });
    let placements = BTreeMap::from([(101, deposit.placement)]);
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &inventory, Some(&placements))
        .await
        .unwrap();
    let input = PrepareIntake {
        management_domain: domain,
        request_id: Uuid::new_v4(),
        library: serial.clone(),
        barcode: barcode.into(),
    };
    let routes = BTreeMap::from([(serial.clone(), route)]);
    let scope = catalog.intake_scope(&routes, &input).await.unwrap();
    let proof = catalog
        .prepare_intake(&routes, principal, &input, &scope)
        .await
        .unwrap();
    let request = IntakeRequest {
        version: Some(2),
        management_domain: Some(domain),
        source_proofs: Some(serde_json::from_value(proof["source_proofs"].clone()).unwrap()),
        request_id: input.request_id,
        logical_library: None,
        physical_library: Some(serial.clone()),
        handoff_generation: None,
        deposit_generation: Some(deposit.generation),
    };
    let admission = catalog
        .ie_intake_preview(&serial, route, domain, principal, barcode, &request)
        .await
        .unwrap();
    assert!(matches!(admission, Admission::Claim(_)));
    let receipt = catalog.request_ie_intake(route, &admission).await.unwrap();
    assert_eq!(receipt["execution"]["phase"], "waiting_resource");
    // A new preparation behind an existing claim must not search for a
    // destination until its own admission becomes eligible.
    inventory["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    inventory["unavailable_storage"] = json!([1001, 1003, 1004]);
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &inventory, Some(&placements))
        .await
        .unwrap();
    let mut unrelated = crate::managed_catalog::control::management::prefix(ns, b'C');
    unrelated.push(b'h');
    crate::managed_catalog::append_component(&mut unrelated, serial.as_bytes());
    unrelated.extend_from_slice(&1002u16.to_be_bytes());
    let tr = catalog.db.create_trx().unwrap();
    tr.set(&unrelated, b"invalid selected pool home");
    let mut later = request.clone();
    later.request_id = Uuid::new_v4();
    later.version = None;
    later.management_domain = None;
    later.source_proofs = None;
    assert!(matches!(
        candidate(
            &library_observations::MoveInventory::new(&tr, ns, &serial),
            domain,
            principal,
            barcode,
            SourceRequest::Direct(&later)
        )
        .await
        .unwrap(),
        Admission::Claim(_)
    ));
    assert!(require_free(&tr, &serial, 101).await.is_err());
    assert!(
        current(&tr, ns, &serial, later.request_id)
            .await
            .unwrap()
            .is_none()
    );
    drop(tr);
    let tr = catalog.db.create_trx().unwrap();
    let saved = current(&tr, ns, &serial, request.request_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        saved
            .assignment
            .as_ref()
            .is_some_and(|original| original.value.is_none())
    );
    let mut foreign = saved.clone();
    foreign.request.request_id = Uuid::new_v4();
    foreign.domain = Uuid::new_v4();
    foreign.source = 102;
    foreign.order = 2;
    let bad = index(&serial, 100);
    let foreign_key = index(&serial, 102);
    tr.set(&bad, b"invalid");
    write(&tr, &foreign_key, &foreign.request.request_id).unwrap();
    write(&tr, &key(&serial, foreign.request.request_id), &foreign).unwrap();
    tr.commit().await.unwrap();
    let tr = catalog.db.create_trx().unwrap();
    assert!(ordered(&tr, ns, &serial).await.is_err());
    assert_eq!(schedulable(&tr, ns, &serial).await.unwrap().len(), 1);
    assert!(require_free(&tr, &serial, 100).await.is_err());
    drop(tr);
    inventory["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    inventory["unavailable_storage"] = json!([]);
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &inventory, Some(&placements))
        .await
        .unwrap();
    let task = catalog
        .arm_claim(route, &serial, claim)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.request.request_id, request.request_id);
    assert_eq!(task.plan.destination.address, 1001);
    let tr = catalog.db.create_trx().unwrap();
    assert!(
        current(&tr, ns, &serial, request.request_id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        tr.get(&bad, false).await.unwrap().as_deref(),
        Some(b"invalid".as_slice())
    );
    assert!(
        current(&tr, ns, &serial, foreign.request.request_id)
            .await
            .unwrap()
            .as_ref()
            == Some(&foreign)
    );
    assert!(
        tr.get(&native_device::library_gate(ns, &serial), false)
            .await
            .unwrap()
            .is_some()
    );
    drop(tr);
    // The admitted task is already pinned to 1001. A different slot's
    // damaged pool reservation must not participate in its revalidation.
    inventory["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    inventory["unavailable_storage"] = json!([1001]);
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &inventory, Some(&placements))
        .await
        .unwrap();
    let tr = catalog.db.create_trx().unwrap();
    tr.set(&unrelated, b"invalid selected pool home");
    let result = plan(
        &tr,
        ns,
        &serial,
        domain,
        principal,
        barcode,
        SourceRequest::Direct(&request),
    )
    .await;
    assert!(
        matches!(&result, Err(error) if matches!(error.domain(), CatalogError::Incomplete)),
        "pinned home returned {:?}",
        result.as_ref().err()
    );
    assert_eq!(
        tr.get(&unrelated, false).await.unwrap().as_deref(),
        Some(b"invalid selected pool home".as_slice())
    );
    assert_eq!(
        task_at(&tr, ns, &serial, request.request_id)
            .await
            .unwrap()
            .unwrap()
            .plan
            .destination
            .address,
        1001
    );
    drop(tr);
    inventory["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    inventory["unavailable_storage"] = json!([]);
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &inventory, Some(&placements))
        .await
        .unwrap();
    let tr = catalog.db.create_trx().unwrap();
    tr.set(&unrelated, b"invalid selected pool home");
    let original = plan(
        &tr,
        ns,
        &serial,
        domain,
        principal,
        barcode,
        SourceRequest::Direct(&request),
    )
    .await
    .unwrap();
    assert_eq!(original.plan.destination.address, 1001);
    drop(tr);
    let tr = catalog.db.create_trx().unwrap();
    // Oversized corrupted queues are suspended, without deleting any index.
    for address in 1000..1511 {
        tr.set(&index(&serial, address), b"invalid");
    }
    tr.commit().await.unwrap();
    let tr = catalog.db.create_trx().unwrap();
    assert!(schedulable(&tr, ns, &serial).await.unwrap().is_empty());
    assert!(ordered(&tr, ns, &serial).await.is_err());
    assert_eq!(
        read_page(&tr, &physical_key(&serial, 0x04, &[]), None, 514, false)
            .await
            .unwrap()
            .items
            .len(),
        513
    );
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn waiting_intake_requires_original_assignment() {
    use super::super::tests::new_physical_library;
    use crate::managed_catalog::control::{
        ActivePoolCreation, PoolPolicy, PoolRecord, VolumePlacement, active_pools, assignment_key,
        barcode_key, encode_assignment_state, encode_namespace_assignment, encode_placement,
        namespace_assignment_key, placement_key,
    };
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, domain, ns, route, claim) = new_physical_library(&catalog).await;
    let principal = Uuid::new_v4();
    let barcode = "WAITL8";
    let pool = Uuid::new_v4();
    let volume = Uuid::new_v4();
    let identity = Uuid::new_v4();
    let deposit = door::Deposit {
        generation: Uuid::new_v4(),
        layout: Uuid::new_v4(),
        barcode: barcode.into(),
        placement: [7; 24],
        quarantined: false,
        media_identity: Some(identity),
    };
    let map = ElementAddressMap {
        transport_start: 0,
        transport_count: 1,
        storage_start: 1001,
        storage_count: 4,
        ie_start: 101,
        ie_count: 1,
        dt_start: 1,
        dt_count: 1,
    };
    let tr = catalog.db.create_trx().unwrap();
    let pool_record = PoolRecord {
        id: pool,
        library_serial: serial.clone(),
        name: "waiting-test".into(),
        file_limit: 1,
        created_at_millis: 1,
        policy: PoolPolicy::default(),
        revision: 1,
    };
    assert!(matches!(
        active_pools::create_pool_at(&tr, ns, None, false, false, &pool_record)
            .await
            .unwrap(),
        ActivePoolCreation::Created(_)
    ));
    tr.set(
        &namespace_assignment_key(ns, pool, &serial, barcode),
        &encode_namespace_assignment(&serial, barcode),
    );
    let assignment = assignment_key(&serial, barcode);
    tr.set(
        &assignment,
        &encode_assignment_state(ns, pool, Some(volume), 1, false, false),
    );
    tr.set(&barcode_key(&serial, barcode), volume.as_bytes());
    tr.set(
        &placement_key(volume),
        &encode_placement(&VolumePlacement {
            namespace: ns,
            pool_id: pool,
            volume_id: volume,
            library_serial: serial.clone(),
            barcode: barcode.into(),
        }),
    );
    write(&tr, &door::deposit_key(&serial, 101), &deposit).unwrap();
    write(
        &tr,
        &physical_key(&serial, b'l', &[]),
        &SharedIeLayout {
            robot_only: false,
            generation: deposit.layout,
            slots: BTreeSet::from([101]),
        },
    )
    .unwrap();
    history::record(
        &tr,
        &serial,
        &SharedExport {
            namespace: ns,
            operation: Uuid::new_v4(),
            principal,
            logical_library: None,
            layout: deposit.layout,
            plan: MovePlan {
                version: 1,
                barcode: barcode.into(),
                captured_at: chrono::Utc::now().to_rfc3339(),
                map: map.clone(),
                source: MoveLocation {
                    address: 1001,
                    kind: MoveLocationKind::Storage,
                    drive_serial: None,
                },
                destination: MoveLocation {
                    address: 101,
                    kind: MoveLocationKind::ImportExport,
                    drive_serial: None,
                },
                home_address: Some(1001),
            },
        },
    )
    .await
    .unwrap();
    tr.commit().await.unwrap();
    let mut inventory = json!({
        "library_serial":serial,"owner":claim.node,"round":claim.round,
        "observed_at":chrono::Utc::now().to_rfc3339(),
        "scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001",
        "num_of_slots":map.storage_count,"num_of_ieslots":map.ie_count,
        "slot_layout":{"storage_start":map.storage_start,"ie_start":map.ie_start},"move_map":map,
        "unavailable_storage":[1001,1002,1003,1004],
        "volumes":[{"barcode":barcode,"address":101,"element_type":3,"medium_type":1,
            "source_address":null,"home_slot":null,"media_identity":identity}],
        "drives":[{"serial":format!("DRV-{serial}"),"address":1,"barcode":null}]
    });
    let placements = BTreeMap::from([(101, deposit.placement)]);
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &inventory, Some(&placements))
        .await
        .unwrap();
    let routes = BTreeMap::from([(serial.clone(), route)]);
    let input = PrepareIntake {
        management_domain: domain,
        request_id: Uuid::new_v4(),
        library: serial.clone(),
        barcode: barcode.into(),
    };
    let scope = catalog.intake_scope(&routes, &input).await.unwrap();
    let proof = catalog
        .prepare_intake(&routes, principal, &input, &scope)
        .await
        .unwrap();
    let request = IntakeRequest {
        version: Some(2),
        management_domain: Some(domain),
        source_proofs: Some(serde_json::from_value(proof["source_proofs"].clone()).unwrap()),
        request_id: input.request_id,
        logical_library: None,
        physical_library: Some(serial.clone()),
        handoff_generation: None,
        deposit_generation: Some(deposit.generation),
    };
    let admission = catalog
        .ie_intake_preview(&serial, route, domain, principal, barcode, &request)
        .await
        .unwrap();
    assert!(matches!(admission, Admission::Claim(_)));
    catalog.request_ie_intake(route, &admission).await.unwrap();
    // A policy revision changes while the original medium and home are unchanged.
    let tr = catalog.db.create_trx().unwrap();
    tr.set(
        &assignment,
        &encode_assignment_state(ns, pool, Some(volume), 2, false, false),
    );
    tr.commit().await.unwrap();
    assert!(
        catalog
            .arm_claim(route, &serial, claim)
            .await
            .unwrap()
            .is_none()
    );
    let tr = catalog.db.create_trx().unwrap();
    let saved = current(&tr, ns, &serial, request.request_id)
        .await
        .unwrap()
        .unwrap();
    assert!(saved.phase == ClaimPhase::ClaimEnded);
    let stored = saved.assignment.as_ref().unwrap().value.as_ref().unwrap();
    assert_eq!(stored["pool"], pool.to_string());
    assert_eq!(stored["volume"], volume.to_string());
    assert_eq!(stored["revision"], 1);
    assert_eq!(stored["online"], false);
    assert!(tr.get(&index(&serial, 101), false).await.unwrap().is_none());
    assert!(
        tr.get(&native_device::library_gate(ns, &serial), false)
            .await
            .unwrap()
            .is_none()
    );

    drop(tr);

    let new_wait = || async {
        let mut next = request.clone();
        next.request_id = Uuid::new_v4();
        let input = PrepareIntake {
            management_domain: domain,
            request_id: next.request_id,
            library: serial.clone(),
            barcode: barcode.into(),
        };
        let proof = catalog
            .prepare_intake(&routes, principal, &input, &scope)
            .await
            .unwrap();
        next.source_proofs = Some(serde_json::from_value(proof["source_proofs"].clone()).unwrap());
        let admission = catalog
            .ie_intake_preview(&serial, route, domain, principal, barcode, &next)
            .await
            .unwrap();
        assert!(matches!(admission, Admission::Claim(_)));
        catalog.request_ie_intake(route, &admission).await.unwrap();
        next
    };

    // An old record with no persisted assignment can be queried and
    // replayed, but never acquire a mechanical gate after upgrade.
    let legacy = new_wait().await;
    let tr = catalog.db.create_trx().unwrap();
    let mut saved = current(&tr, ns, &serial, legacy.request_id)
        .await
        .unwrap()
        .unwrap();
    saved.assignment = None;
    write(&tr, &key(&serial, legacy.request_id), &saved).unwrap();
    tr.commit().await.unwrap();
    let replay = catalog
        .ie_intake_preview(&serial, route, domain, principal, barcode, &legacy)
        .await
        .unwrap();
    assert!(
        matches!(replay, Admission::Claim(wait) if wait.assignment.is_none() && wait.phase == ClaimPhase::WaitingResource)
    );
    assert!(
        catalog
            .arm_claim(route, &serial, claim)
            .await
            .unwrap()
            .is_none()
    );
    let tr = catalog.db.create_trx().unwrap();
    let legacy = current(&tr, ns, &serial, legacy.request_id)
        .await
        .unwrap()
        .unwrap();
    assert!(legacy.phase == ClaimPhase::ClaimEnded && legacy.assignment.is_none());
    assert!(tr.get(&index(&serial, 101), false).await.unwrap().is_none());
    assert!(
        tr.get(&native_device::library_gate(ns, &serial), false)
            .await
            .unwrap()
            .is_none()
    );
    drop(tr);

    // A new claim with the current assignment can arm the original home.
    let valid = new_wait().await;
    inventory["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    inventory["unavailable_storage"] = json!([]);
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &inventory, Some(&placements))
        .await
        .unwrap();
    let mut task = catalog
        .arm_claim(route, &serial, claim)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.request.request_id, valid.request_id);
    assert_eq!(task.plan.destination.address, 1001);
    assert_eq!(task.assignment.as_ref().unwrap()["revision"], 2);

    // Seed the durable intent for the final preflight without issuing a
    // device command. A later revision change must revoke MOVE permission.
    let command = Uuid::new_v4();
    task.phase = IntakePhase::Moving {
        command,
        lock: [8; 24],
    };
    let tr = catalog.db.create_trx().unwrap();
    save(&tr, &task).unwrap();
    tr.commit().await.unwrap();
    assert!(
        catalog
            .ie_intake_move_allowed(route, claim, &serial, valid.request_id, command)
            .await
            .unwrap()
    );
    let tr = catalog.db.create_trx().unwrap();
    tr.set(
        &assignment,
        &encode_assignment_state(ns, pool, Some(volume), 3, false, true),
    );
    tr.commit().await.unwrap();
    assert!(
        !catalog
            .ie_intake_move_allowed(route, claim, &serial, valid.request_id, command)
            .await
            .unwrap()
    );
    let tr = catalog.db.create_trx().unwrap();
    assert!(pending_at(&tr, ns, &serial).await.unwrap().as_ref() == Some(&task));
}
