//! One claim per deposit, with no mechanical gate until a home is available.
use super::*;

#[derive(Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Waiting {
    pub(super) request: IntakeRequest,
    pub(super) principal: Uuid,
    pub(super) domain: Uuid,
    pub(super) namespace: Uuid,
    pub(super) scope: MoveBatchScope,
    pub(super) layout: Uuid,
    pub(super) source: u16,
    pub(super) generation: Uuid,
    pub(super) placement: [u8; 24],
    pub(super) identity: Uuid,
    pub(super) barcode: String,
    pub(super) deadline: i64,
    pub(super) phase: ClaimPhase,
}

#[derive(Clone, Copy, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum ClaimPhase {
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
                    "barcode":wait.barcode,"logical_library":wait.request.logical_library,"queue_deadline":wait.deadline,
                    "execution":{"phase":wait.phase},"status_url":format!("/libraries/{serial}/admin/ie-intakes/{id}")})
            }
        }
    }
    pub(crate) fn issuance_scope(&self) -> Option<Value> {
        match self {
            Self::Task(task)=>task.issuance_scope(),
            Self::Claim(wait)=>(wait.phase==ClaimPhase::WaitingResource).then(||json!({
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

pub(super) async fn require_free(tr: &Transaction, serial: &str, address: u16) -> Result<()> {
    if tr.get(&index(serial, address), false).await?.is_some() {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

fn finish(tr: &Transaction, wait: &mut Waiting, phase: ClaimPhase) -> Result<()> {
    let serial = wait.scope.library_serial.clone();
    wait.phase = phase;
    tr.clear(&index(&serial, wait.source));
    write(tr, &key(&serial, wait.request.request_id), wait)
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
                        if task_at(&tr, ns, serial, id).await?.is_some() {
                            return Err(CatalogError::IdempotencyMismatch);
                        }
                        require_free(&tr, serial, wait.source).await?;
                        if read_page(&tr, &physical_key(serial, 0x04, &[]), None, 256, false)
                            .await?
                            .items
                            .len()
                            >= 256
                        {
                            return Err(CatalogError::PoolBusy);
                        }
                        let Admission::Claim(mut fresh) = candidate(
                            &tr,
                            ns,
                            serial,
                            wait.domain,
                            wait.principal,
                            &wait.barcode,
                            &wait.request,
                        )
                        .await?
                        else {
                            return Err(CatalogError::OwnerFenced);
                        };
                        if *fresh != *wait {
                            return Err(CatalogError::OwnerFenced);
                        }
                        native_device::require_library_available(&tr, ns, serial).await?;
                        exclusion::require_available_at(&tr, ns, serial).await?;
                        require_unreserved_barcode_at(&tr, serial, &wait.barcode).await?;
                        history::check_identity(&tr, serial, &wait.barcode, wait.identity, true)
                            .await?;
                        fresh.deadline = deadline;
                        write(&tr, &key(serial, id), &fresh)?;
                        write(&tr, &index(serial, wait.source), &id)?;
                        Ok(Admission::Claim(fresh).receipt())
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
        let Admission::Claim(wait) = admission else {
            return Err(CatalogError::PoolBusy);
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
                            .ok_or(CatalogError::PoolBusy)?;
                        if saved.principal != wait.principal
                            || saved.domain != wait.domain
                            || saved.request != wait.request
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if saved.phase == ClaimPhase::WaitingResource {
                            finish(&tr, &mut saved, ClaimPhase::Cancelled)?;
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
                        let prefix = physical_key(serial, 0x04, &[]);
                        let page = read_page(&tr, &prefix, None, 256, false).await?;
                        if page.items.is_empty() {
                            return Ok(None);
                        }
                        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        for (k, raw) in page.items {
                            let id = serde_json::from_slice::<Uuid>(&raw)
                                .map_err(|_| CatalogError::Corrupt("等槽索引无效"))?;
                            let mut wait = current(&tr, ns, serial, id)
                                .await?
                                .ok_or(CatalogError::Incomplete)?;
                            if wait.phase != ClaimPhase::WaitingResource
                                || index(serial, wait.source) != k
                            {
                                return Err(CatalogError::Incomplete);
                            }
                            require_management_domain(&tr, wait.domain).await?;
                            if chrono::Utc::now().timestamp() >= wait.deadline {
                                finish(&tr, &mut wait, ClaimPhase::Expired)?;
                                continue;
                            }
                            let task = match candidate(
                                &tr,
                                ns,
                                serial,
                                wait.domain,
                                wait.principal,
                                &wait.barcode,
                                &wait.request,
                            )
                            .await
                            {
                                Ok(Admission::Claim(_)) => continue,
                                Ok(Admission::Task(task))
                                    if task.first_intake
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
                                Err(err) if !matches!(err.domain(), CatalogError::Invalid(_)) => {
                                    return Err(err);
                                }
                                _ => {
                                    finish(&tr, &mut wait, ClaimPhase::ClaimEnded)?;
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
                            require_unreserved_barcode_at(&tr, serial, &task.plan.barcode).await?;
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
