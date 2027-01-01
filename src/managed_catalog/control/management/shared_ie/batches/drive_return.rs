//! Pin a drive return to its original mount and run it through the managed MOVE task.
use super::*;
use crate::managed_catalog::control::library_observations::{
    DriveMountProof, SourceEvidence, current_drive_mount_at, current_ie_inventory_at,
};
use crate::managed_catalog::drive_ownership::recall::pending;
use crate::scsi::transport::DriveMountGeneration;

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DriveReturn {
    pub(super) namespace: Uuid,
    logical_library: Option<Uuid>,
    logical_revision: Option<u64>,
    mount: DriveMountProof,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history_revision: Option<Uuid>,
    pub(super) plan: MovePlan,
    pub(super) assignment: Option<Value>,
}

impl DriveReturn {
    pub(super) async fn source_evidence(
        &self,
        tr: &Transaction,
        serial: &str,
    ) -> Result<SourceEvidence> {
        let evidence = library_observations::source_evidence_at(
            tr,
            self.namespace,
            serial,
            &self.plan.barcode,
            self.mount.address,
            Some(self.mount.generation.0),
            Some(self.mount.media_identity),
        )
        .await?;
        if evidence == SourceEvidence::Current
            && current_drive_mount_at(tr, self.namespace, serial, &self.plan.barcode)
                .await?
                .is_none()
        {
            return Ok(SourceEvidence::Missing);
        }
        Ok(evidence)
    }

    // Repeat the ordinary MOVE check both at admission and when deciding
    // whether this queued child can take precedence over a later batch.
    async fn drive_busy(
        &self,
        tr: &Transaction,
        serial: &str,
        child: &ManagementRequest,
    ) -> Result<bool> {
        match moves::require_prepare_at(tr, self.namespace, serial, child, &self.plan, None).await {
            Ok(()) => Ok(false),
            Err(e)
                if matches!(
                    e.domain(),
                    CatalogError::PoolBusy | CatalogError::Incomplete | CatalogError::OwnerFenced
                ) =>
            {
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }

    async fn waiting_for_home(&self, tr: &Transaction, ns: Uuid, serial: &str) -> Result<bool> {
        let Some(inventory) = current_ie_inventory_at(tr, ns, serial).await? else {
            return Ok(true);
        };
        let home = self.plan.destination.address;
        if !inventory.storage_blocked(home) {
            return Ok(false);
        }
        Ok(current_drive_mount_at(tr, ns, serial, &self.plan.barcode)
            .await?
            .is_some_and(|(mount, _)| mount == self.mount))
    }

    // Before handoff there is no child or retry record. Use the current
    // inventory and the same readiness check as admission, even on the 202.
    pub(super) async fn waiting_reason(
        &self,
        tr: &Transaction,
        serial: &str,
        operation: Uuid,
    ) -> Result<Option<&'static str>> {
        match self.source_evidence(tr, serial).await? {
            SourceEvidence::Missing => return Ok(Some("source_unavailable")),
            SourceEvidence::Changed => return Ok(None),
            SourceEvidence::Current => {}
        }
        if self.waiting_for_home(tr, self.namespace, serial).await? {
            return Ok(Some("storage_unavailable"));
        }
        let child = self.request(
            serial,
            window(tr, self.namespace).await?.accepting,
            operation,
        )?;
        Ok(self
            .drive_busy(tr, serial, &child)
            .await?
            .then_some("drive_busy"))
    }

    pub(super) async fn bind_mount(&self, tr: &Transaction, serial: &str) -> Result<()> {
        history::check_identity(
            tr,
            serial,
            &self.plan.barcode,
            self.mount.media_identity,
            true,
        )
        .await?;
        Ok(())
    }

    pub(super) fn same_path(&self, other: &Self) -> bool {
        let mut other = other.clone();
        other.plan.captured_at.clone_from(&self.plan.captured_at);
        *self == other
    }

    fn request(&self, serial: &str, epoch: u64, operation: Uuid) -> Result<ManagementRequest> {
        let assignment = self.assignment.as_ref().unwrap_or(&Value::Null);
        let mut change = json!({"kind":"media-move","barcode":self.plan.barcode,
            "destination":"homeslot","pool":assignment["pool"],
            "volume":assignment["volume"],"revision":assignment["revision"]});
        if let Some(logical) = self.logical_library {
            change["logical_library"] = json!(logical);
        }
        ManagementRequest::parse(json!({
            "version":1,"library":serial,"namespace":self.namespace,"epoch":epoch,
            "operation":operation,"change":change
        }))
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DriveReturnBinding {
    pub(crate) domain: Uuid,
    pub(crate) principal: Uuid,
    pub(crate) scope: MoveBatchScope,
    epoch: u64,
    queue_order: u64,
    queue_deadline: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry: Option<DriveRetry>,
    path: DriveReturn,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmed_revision: Option<Uuid>,
}

#[derive(Clone, Deserialize, Serialize)]
struct DriveRetry {
    failed_at_millis: i64,
    backoff_seconds: u16,
    after_millis: i64,
    reason: String,
}

impl DriveRetry {
    // Allow one round of other authorization checks (3s timeout plus
    // polling). A stream of new failures cannot extend this indefinitely.
    fn deferred_at(&self, now: i64, last_timeout: i64) -> bool {
        now < self.after_millis
            || (self.reason == "authorization_unavailable"
                && now.saturating_sub(last_timeout) < 5000
                && now.saturating_sub(self.failed_at_millis) < MAX_QUEUED as i64 * 4000)
    }
}

impl DriveReturnBinding {
    pub(in crate::managed_catalog::control) async fn identity_rejection(
        &self,
        tr: &Transaction,
    ) -> Result<Option<(&'static str, CatalogError)>> {
        let current = match history::check_identity(
            tr,
            &self.scope.library_serial,
            &self.path.plan.barcode,
            self.media_identity(),
            false,
        )
        .await
        {
            Ok(revision) => revision,
            Err(error) if matches!(error.domain(), CatalogError::Invalid(_)) => {
                return Ok(Some(("identity_unverified", error)));
            }
            Err(error) => return Err(error),
        };
        Ok(
            (current != self.confirmed_revision.or(self.path.history_revision)).then_some((
                "identity_revision_changed",
                CatalogError::Invalid("驱动器归槽介质的身份修订已变化"),
            )),
        )
    }

    pub(in crate::managed_catalog::control) async fn require_identity(
        &self,
        tr: &Transaction,
    ) -> Result<()> {
        match self.identity_rejection(tr).await? {
            Some((_, error)) => Err(error),
            None => Ok(()),
        }
    }

    pub(crate) fn address(&self) -> u16 {
        self.path.mount.address
    }

    pub(crate) fn confirms_original_mount(
        &self,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> bool {
        device.element_media_identity(self.address()) == Some(self.media_identity())
            && device.drive_mount_generation(self.address()) == Some(self.generation())
    }

    pub(crate) fn generation(&self) -> DriveMountGeneration {
        self.path.mount.generation
    }

    pub(crate) fn queue_expired(&self) -> bool {
        chrono::Utc::now().timestamp() >= self.queue_deadline
    }

    pub(in crate::managed_catalog::control) fn deferred(&self) -> bool {
        self.retry
            .as_ref()
            .is_some_and(|r| chrono::Utc::now().timestamp_millis() < r.after_millis)
    }

    pub(in crate::managed_catalog::control) async fn source_evidence(
        &self,
        tr: &Transaction,
        serial: &str,
    ) -> Result<SourceEvidence> {
        self.path.source_evidence(tr, serial).await
    }

    pub(in crate::managed_catalog::control::management) async fn waiting_for_home(
        &self,
        tr: &Transaction,
        serial: &str,
    ) -> Result<bool> {
        self.path
            .waiting_for_home(tr, self.path.namespace, serial)
            .await
    }

    pub(super) async fn wait_reason(
        &self,
        tr: &Transaction,
        serial: &str,
        operation: Uuid,
        now: i64,
        timeouts: &mut BTreeMap<(Uuid, String), i64>,
    ) -> Result<Option<String>> {
        if let Some(retry) = &self.retry {
            let mut last_timeout = i64::MIN;
            if retry.reason == "authorization_unavailable" && now >= retry.after_millis {
                // One bounded queue read per library for the entire receipt.
                let ns = self.path.namespace;
                let key = (ns, serial.to_owned());
                last_timeout = if let Some(&last) = timeouts.get(&key) {
                    last
                } else {
                    let (_, last) = queued_bindings_at(tr, ns, serial, now).await?;
                    timeouts.insert(key, last);
                    last
                };
            }
            if retry.deferred_at(now, last_timeout) {
                return Ok(Some(retry.reason.clone()));
            }
        }
        if self.source_evidence(tr, serial).await? == SourceEvidence::Missing {
            return Ok(Some("source_unavailable".into()));
        }
        if self.waiting_for_home(tr, serial).await? {
            return Ok(Some("storage_unavailable".into()));
        }
        let child = self.path.request(serial, self.epoch, operation)?;
        Ok(self
            .queued_busy(tr, serial, &child)
            .await?
            .then(|| "drive_busy".into()))
    }

    async fn queued_busy(
        &self,
        tr: &Transaction,
        serial: &str,
        child: &ManagementRequest,
    ) -> Result<bool> {
        match self.path.drive_busy(tr, serial, child).await {
            // Invalid tasks still need a turn to record their terminal result.
            Err(e) if matches!(e.domain(), CatalogError::Invalid(_)) => Ok(false),
            other => other,
        }
    }

    pub(crate) fn media_identity(&self) -> Uuid {
        self.path.mount.media_identity
    }

    pub(crate) fn confirms_arrival(
        &self,
        inventory: &Value,
        placements: Option<&BTreeMap<u16, [u8; 24]>>,
        arrival: Option<Uuid>,
    ) -> bool {
        let plan = self.plan();
        let address = plan.destination.address;
        arrival == Some(self.media_identity())
            && placements.is_some_and(|slots| slots.contains_key(&address))
            && inventory["volumes"].as_array().is_some_and(|rows| {
                rows.iter().any(|row| {
                    row["address"] == address
                        && row["barcode"] == plan.barcode
                        && row["element_type"]
                            == crate::changer::element::ElementType::Storage as u8
                        && row["media_identity"] == json!(self.media_identity())
                })
            })
    }

    pub(crate) fn plan(&self) -> &MovePlan {
        &self.path.plan
    }

    pub(in crate::managed_catalog::control) fn matches_mount(
        &self,
        mount: &DriveMountProof,
    ) -> bool {
        &self.path.mount == mount
    }

    pub(in crate::managed_catalog::control) fn require_drive(
        &self,
        claim: DeviceClaim,
    ) -> Result<()> {
        if self.path.mount.drive_claim != claim {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(())
    }
}

fn binding_key(serial: &str, operation: Uuid) -> Vec<u8> {
    physical_key(serial, b'V', operation.as_bytes())
}

pub(in crate::managed_catalog::control) async fn is_drive_return(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    epoch: u64,
    operation: Uuid,
) -> Result<bool> {
    Ok(
        read::<DriveReturnBinding>(tr, &binding_key(serial, operation))
            .await?
            .is_some_and(|binding| binding.epoch == epoch && binding.path.namespace == ns),
    )
}

// Called in the same transaction as queued -> running/failed/cancelled.
// Never release a gate here: an unrelated door or MOVE may own it.
pub(in crate::managed_catalog::control::management) async fn leave_drive_queue(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
) -> Result<()> {
    let Some(binding) = binding_at(tr, serial, request).await? else {
        return Ok(());
    };
    let (key, _) = drive_queue_entry(tr, serial, request, &binding).await?;
    tr.clear(&key);
    Ok(())
}

async fn drive_queue_entry(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
    binding: &DriveReturnBinding,
) -> Result<(Vec<u8>, QueuedItem)> {
    let key = queue_key(serial, binding.queue_order);
    let idx = read::<QueuedItem>(tr, &key)
        .await?
        .filter(|idx| {
            idx.item == request.operation()
                && idx.domain == binding.domain
                && idx.principal == binding.principal
        })
        .ok_or(CatalogError::Corrupt("驱动器归槽缺少原等待索引"))?;
    if tr
        .get(&batch_operation_key(serial, idx.item), false)
        .await?
        .as_deref()
        != Some(idx.batch.as_bytes().as_slice())
    {
        return Err(CatalogError::Corrupt("驱动器归槽等待索引与批次不符"));
    }
    Ok((key, idx))
}

async fn queued_bindings_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    now: i64,
) -> Result<(Vec<(Uuid, DriveReturnBinding)>, i64)> {
    let mut pending = Vec::new();
    let mut last_timeout = i64::MIN;
    let prefix = library_prefix(ns, serial, b'q');
    let page = read_page(tr, &prefix, None, MAX_QUEUED, false).await?;
    if page.next.is_some() {
        return Err(CatalogError::Corrupt("管理队列超过上限"));
    }
    for (key, raw) in page.items {
        if key.len() != prefix.len() + 24 || !raw.is_empty() {
            return Err(CatalogError::Corrupt("管理队列索引编码"));
        }
        let (epoch, operation) = key[prefix.len()..].split_at(8);
        let operation = uuid_from(operation)?;
        if let Some(binding) = read::<DriveReturnBinding>(tr, &binding_key(serial, operation))
            .await?
            .filter(|b| b.epoch == read_u64(epoch) && b.path.namespace == ns)
        {
            if now / 1000 < binding.queue_deadline
                && let Some(retry) = &binding.retry
                && retry.reason == "authorization_unavailable"
            {
                last_timeout = last_timeout.max(retry.failed_at_millis);
            }
            pending.push((operation, binding));
        }
    }
    Ok((pending, last_timeout))
}

// A drive child can be queued without holding the mechanical gate yet.
pub(in crate::managed_catalog::control::management) async fn queued_child_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<ManagementRequest>> {
    let now = chrono::Utc::now().timestamp_millis();
    let (mut pending, last_timeout) = queued_bindings_at(tr, ns, serial, now).await?;
    // Use the same bounded snapshot for the whole round. Only previously
    // timed-out checks yield. Ready children retain their original order.
    pending.sort_unstable_by_key(|(_, binding)| binding.queue_order);
    for (operation, binding) in pending {
        // Skip expired waiters. Expiry, cancellation or an in-flight
        // preparation failure can settle the original queued child.
        if now / 1000 >= binding.queue_deadline
            || binding
                .retry
                .as_ref()
                .is_some_and(|r| r.deferred_at(now, last_timeout))
        {
            continue;
        }
        let (child, _) = task_for_identity(tr, serial, ns, binding.epoch, operation).await?;
        if binding.queued_busy(tr, serial, &child).await? {
            continue;
        }
        return Ok(Some(child));
    }
    Ok(None)
}

pub(in crate::managed_catalog::control) async fn binding_at(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
) -> Result<Option<DriveReturnBinding>> {
    let Some(binding) = read::<DriveReturnBinding>(tr, &binding_key(serial, request.operation()))
        .await?
        .filter(|b| b.epoch == request.epoch() && b.path.namespace == request.namespace())
    else {
        return Ok(None);
    };
    if binding.scope.library_serial != serial
        || binding
            .path
            .request(serial, binding.epoch, request.operation())?
            .fingerprint()
            != request.fingerprint()
    {
        return Err(CatalogError::Corrupt("驱动器归槽检查点与原请求不符"));
    }
    Ok(Some(binding))
}

// Explicit operator evidence may revalidate this one pending operation.
// Never change the original source proof, command, mount or destination.
pub(in super::super) async fn confirm_operation(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    domain: Uuid,
    operation: Uuid,
    identity: Uuid,
    revision: Uuid,
) -> Result<()> {
    let task = moves::pending_at(tr, ns, serial)
        .await?
        .filter(|task| {
            task["request"]["operation"] == json!(operation)
                && matches!(
                    task["execution"]["phase"].as_str(),
                    Some("unloading" | "moving")
                )
        })
        .ok_or(CatalogError::OwnerFenced)?;
    let request = ManagementRequest::parse(task["request"].clone())?;
    let mut binding = binding_at(tr, serial, &request)
        .await?
        .filter(|binding| {
            binding.domain == domain
                && binding.path.namespace == ns
                && binding.media_identity() == identity
        })
        .ok_or(CatalogError::OwnerFenced)?;
    binding.confirmed_revision = Some(revision);
    binding.require_identity(tr).await?;
    write(tr, &binding_key(serial, operation), &binding)
}

pub(super) async fn resolve(
    inventory: &MoveInventory<'_>,
    barcode: &str,
    request: &PrepareMoveBatch,
    logical_filter: Option<Uuid>,
    prepared_home: Option<u16>,
    history_check: history::CheckMode,
) -> Result<Option<ResolvedSource>> {
    let (tr, ns, serial) = inventory.scope();
    let Some(observation) = inventory.drive_observation(barcode).await? else {
        return Ok(None);
    };
    let Some(drive) = observation.drive_serial() else {
        return Ok(None);
    };
    let assignment = ManagedCatalog::verified_assignment(tr, serial, barcode).await?;
    let owner = logical_libraries::drive_library_at(tr, ns, serial, drive).await?;
    let (logical, revision) = owner.unzip();
    if owner.is_none() && logical_libraries::logical_business_enabled_at(tr, serial).await? {
        return Ok(None);
    };
    if logical_filter.is_some_and(|expected| Some(expected) != logical) {
        return Ok(None);
    }
    let scope = MoveBatchScope {
        library_serial: serial.to_owned(),
        logical_library: logical,
    };
    if let Some(rejection) = pool_scope_rejection(tr, ns, &scope, assignment.as_ref()).await? {
        return Ok(Some(rejection));
    }
    let scope = Some(scope);
    let reject = |reason: &str| {
        ResolvedSource::rejected_with_pool(
            scope.clone(),
            reason,
            assignment.as_ref().map(|a| a.pool_id),
        )
    };
    if (request.location == "homeslot"
        && assignment.as_ref().is_some_and(|a| a.volume_id.is_none()))
        || request
            .pool
            .is_some_and(|pool| assignment.as_ref().is_none_or(|a| a.pool_id != pool))
    {
        return Ok(Some(reject("pool_scope_mismatch")));
    }
    if request.location == "ieslot" {
        return Ok(Some(reject("source_in_drive")));
    }
    if assignment.as_ref().is_some_and(|a| a.blacklisted) {
        return Ok(Some(reject("tape_blacklisted")));
    }
    let Some((mount, observed_at)) = observation.mount_after_authorization().await? else {
        return Ok(Some(reject("source_unverified")));
    };
    let history_revision =
        match history::check_identity(tr, serial, barcode, mount.media_identity, false)
            .await
            .map_err(|error| history_check.classify(error))
        {
            Ok(revision) => revision,
            Err(error) if matches!(error.domain(), CatalogError::Invalid(_)) => {
                return Ok(Some(reject("identity_unverified")));
            }
            Err(error) if matches!(error.domain(), CatalogError::DamagedHistory(_)) => {
                return Ok(Some(reject("damaged_history")));
            }
            Err(error) => return Err(error),
        };
    let home = match history::checked_home_address(
        tr,
        ns,
        serial,
        barcode,
        logical,
        history::HomeLocation::Drive {
            map: &mount.map,
            expected: prepared_home,
        },
        assignment.as_ref(),
    )
    .await
    .map_err(|error| history_check.classify(error))
    {
        Ok(Some(home)) => home,
        Ok(None) => return Ok(Some(reject("home_unverified"))),
        Err(error) if matches!(error.domain(), CatalogError::HomeConflict) => {
            return Ok(Some(reject("home_conflict")));
        }
        Err(error) if matches!(error.domain(), CatalogError::DamagedHistory(_)) => {
            return Ok(Some(reject("damaged_history")));
        }
        Err(error) => return Err(error),
    };
    if logical_libraries::storage_library_at(tr, ns, serial, home).await? != owner {
        return Ok(Some(reject("home_unverified")));
    }
    // An already prepared return keeps waiting for its exact destination.
    // The arming path checks current capacity again before enqueuing the child.
    if prepared_home != Some(home)
        && inventory
            .ie_inventory()
            .await?
            .is_none_or(|sample| sample.storage_blocked(home))
    {
        return Ok(Some(reject("home_unavailable")));
    }
    let plan = MovePlan {
        version: 1,
        barcode: barcode.to_owned(),
        captured_at: observed_at,
        map: mount.map.clone(),
        source: MoveLocation {
            address: mount.address,
            kind: MoveLocationKind::Drive,
            drive_serial: Some(mount.drive.clone()),
        },
        destination: MoveLocation {
            address: home,
            kind: MoveLocationKind::Storage,
            drive_serial: None,
        },
        home_address: Some(home),
    };
    plan.validate()?;
    let path = DriveReturn {
        namespace: ns,
        logical_library: logical,
        logical_revision: revision,
        history_revision,
        mount,
        plan,
        assignment: assignment.as_ref().map(TapeAssignment::to_json),
    };
    let child = path.request(serial, 1, request.request_id)?;
    match logical_libraries::require_mechanical_locations(
        tr,
        ns,
        serial,
        &child,
        &[&path.plan.source, &path.plan.destination],
        Some(home),
    )
    .await
    {
        Ok(()) => {}
        Err(error)
            if matches!(
                error.domain(),
                CatalogError::Invalid(_) | CatalogError::PoolBusy | CatalogError::Incomplete
            ) =>
        {
            return Ok(Some(reject("home_unavailable")));
        }
        Err(error) => return Err(error),
    }
    Ok(Some(ResolvedSource {
        rejected_pool: None,
        scope,
        source: None,
        inbound: None,
        drive: Some(path),
        reason: None,
    }))
}

pub(super) enum BindingCheck {
    Current,
    Missing,
    Rejected(String),
}

pub(super) async fn check_binding(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &PrepareMoveBatch,
    path: &DriveReturn,
    history_check: history::CheckMode,
) -> Result<BindingCheck> {
    if ns != path.namespace {
        return Ok(BindingCheck::Rejected("source_proof_stale".into()));
    }
    let found = resolve(
        &MoveInventory::new(tr, ns, serial),
        &path.plan.barcode,
        request,
        path.logical_library,
        Some(path.plan.destination.address),
        history_check,
    )
    .await?;
    // The FDB read version is stable, but inventory freshness uses wall time.
    // Recheck last so a sample expiring during resolution keeps its queue slot.
    match path.source_evidence(tr, serial).await? {
        SourceEvidence::Changed => {
            return Ok(BindingCheck::Rejected("original_drive_mount_ended".into()));
        }
        SourceEvidence::Missing => return Ok(BindingCheck::Missing),
        SourceEvidence::Current => {}
    }
    let Some(found) = found else {
        return Ok(BindingCheck::Rejected("source_proof_stale".into()));
    };
    if let Some(fresh) = found.drive {
        if path.same_path(&fresh) {
            return Ok(BindingCheck::Current);
        }
        if fresh.history_revision != path.history_revision {
            return Ok(BindingCheck::Rejected("identity_revision_changed".into()));
        }
    }
    Ok(BindingCheck::Rejected(
        found.reason.unwrap_or_else(|| "source_proof_stale".into()),
    ))
}

pub(super) async fn receipt(
    tr: &Transaction,
    serial: &str,
    path: &DriveReturn,
    operation: Uuid,
) -> Result<Option<(Value, DriveReturnBinding)>> {
    let Some(binding) = read::<DriveReturnBinding>(tr, &binding_key(serial, operation)).await?
    else {
        return Ok(None);
    };
    if !binding.path.same_path(path) || binding.scope.library_serial != serial {
        return Err(CatalogError::Corrupt("驱动器归槽回执与原路径不符"));
    }
    let task = read_task_at(tr, path.namespace, serial, binding.epoch, operation)
        .await?
        .ok_or(CatalogError::Corrupt("驱动器归槽缺少原 MOVE 任务"))?;
    if task["status"] == "succeeded" {
        for field in ["unload_command", "move_command"] {
            if task["result"][field]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
                .is_none_or(|id| id.is_nil())
            {
                return Err(CatalogError::Corrupt("驱动器归槽成功回执缺少原命令号"));
            }
        }
    }
    Ok(Some((task, binding)))
}

pub(super) async fn cancel(
    tr: &Transaction,
    serial: &str,
    path: &DriveReturn,
    operation: Uuid,
) -> Result<Option<Value>> {
    let Some((task, _)) = receipt(tr, serial, path, operation).await? else {
        return Ok(None);
    };
    let request = ManagementRequest::parse(task["request"].clone())?;
    if task["status"] == "running" && task["execution"]["phase"] == "prepared" {
        moves::request_prepared_drive_cancel(tr, serial, &request, &path.plan).await?;
        return Ok(None);
    }
    if task["status"] != "queued" {
        return Ok(None);
    }
    let settled =
        cancel_queued_at(tr, serial, path.mount.changer_claim.round, &request, task).await?;
    Ok(Some(settled))
}

impl ManagedCatalog {
    pub(crate) async fn end_queued_drive_mount(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        request: &ManagementRequest,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        handoff::drive::require_admitting(&tr, ns, serial).await?;
                        if request.namespace() != ns
                            || read_task(&tr, serial, request).await?["status"] != "queued"
                        {
                            return Ok(());
                        }
                        let binding = binding_at(&tr, serial, request)
                            .await?
                            .ok_or(CatalogError::OwnerFenced)?;
                        let (queue, idx) =
                            drive_queue_entry(&tr, serial, request, &binding).await?;
                        reconcile_waiter(&tr, ns, serial, queue, &idx, now, WaiterCheck::MountEnded)
                            .await
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    // A slow scope cannot monopolize the physical queue. Freeze the
    // retry time outside the FDB callback, including commit-unknown retries.
    pub(crate) async fn defer_drive_return(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        request: &ManagementRequest,
        reason: &'static str,
    ) -> Result<()> {
        let jitter = i64::from(Uuid::new_v4().as_bytes()[0]) * 4;
        let now = chrono::Utc::now().timestamp_millis();
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        if request.namespace() != ns
                            || read_task(&tr, serial, request).await?["status"] != "queued"
                        {
                            return Ok(());
                        }
                        let mut binding = binding_at(&tr, serial, request)
                            .await?
                            .ok_or(CatalogError::OwnerFenced)?;
                        if !binding.queue_expired()
                            && binding.retry.as_ref().is_none_or(|r| r.after_millis <= now)
                        {
                            // Repeated slow checks need a progressively wider window
                            // for other scopes, never a new queue position.
                            let backoff_seconds = binding
                                .retry
                                .as_ref()
                                .map_or(7, |r| r.backoff_seconds.saturating_mul(2).min(300));
                            binding.retry = Some(DriveRetry {
                                failed_at_millis: now,
                                backoff_seconds,
                                after_millis: now + i64::from(backoff_seconds) * 1000 + jitter,
                                reason: reason.into(),
                            });
                            write(&tr, &binding_key(serial, request.operation()), &binding)?;
                        }
                        Ok(())
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn try_queue_drive_return(
        &self,
        route: ActiveLibraryRoute,
        serial: &str,
        claim: DeviceClaim,
        order: u64,
        operation: Uuid,
    ) -> Result<bool> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let Some((queue, idx)) =
                            queued_return_at(&tr, ns, serial, claim, order, operation).await?
                        else {
                            return Ok(false);
                        };
                        match handoff::drive::require_admitting(&tr, ns, serial).await {
                            Err(error) if matches!(error.domain(), CatalogError::OwnerFenced) => {
                                return Ok(false);
                            }
                            other => other?,
                        }
                        let (key, mut saved, pos) = dispatch::indexed(&tr, &idx).await?;
                        let original = &saved.prepared.items[pos].resolution;
                        let Some(path) = &original.drive else {
                            return Ok(false);
                        };
                        let scope = original
                            .scope
                            .as_ref()
                            .filter(|scope| scope.library_serial == serial)
                            .ok_or(CatalogError::Corrupt("归槽队列缺少原授权范围"))?;
                        if saved.items[pos].state == BatchItemState::Dispatching {
                            return Ok(false);
                        }
                        if saved.items[pos].state != BatchItemState::WaitingResource
                            || saved.items[pos]
                                .queue_order
                                .is_none_or(|order| queue_key(serial, order) != queue)
                            || idx.domain != saved.prepared.request.management_domain
                            || idx.principal != saved.prepared.principal
                        {
                            return Err(CatalogError::Corrupt("归槽队列与原范围不符"));
                        }
                        let reason = if chrono::Utc::now().timestamp() >= saved.queue_deadline {
                            Some("queue_deadline_exceeded".into())
                        } else {
                            match check_binding(
                                &tr,
                                ns,
                                serial,
                                &saved.prepared.request,
                                path,
                                history::CheckMode::Execution,
                            )
                            .await?
                            {
                                BindingCheck::Missing => return Ok(false),
                                BindingCheck::Current
                                    if path.waiting_for_home(&tr, ns, serial).await? =>
                                {
                                    return Ok(false);
                                }
                                BindingCheck::Current => None,
                                BindingCheck::Rejected(reason) => Some(reason),
                            }
                        };
                        if let Some(reason) = reason {
                            saved.items[pos] = BatchItemResult::reject(reason);
                            write(&tr, &key, &saved)?;
                            tr.clear(&queue);
                            return Ok(false);
                        }
                        if pending(&tr, ns, serial).await?.is_some()
                            || exclusion::current_at(&tr, ns, serial).await?.is_some()
                        {
                            return Ok(false);
                        }
                        match native_device::require_library_available(&tr, ns, serial).await {
                            Err(error) if matches!(error.domain(), CatalogError::PoolBusy) => {
                                return Ok(false);
                            }
                            other => other?,
                        }
                        let epoch = window(&tr, ns).await?.accepting;
                        let child = path.request(serial, epoch, idx.item)?;
                        let binding = DriveReturnBinding {
                            domain: idx.domain,
                            principal: idx.principal,
                            scope: scope.clone(),
                            path: path.clone(),
                            confirmed_revision: None,
                            epoch,
                            queue_order: order,
                            queue_deadline: saved.queue_deadline,
                            retry: None,
                        };
                        let binding_key = binding_key(serial, idx.item);
                        if tr.get(&binding_key, false).await?.is_some()
                            || read_task_at(&tr, ns, serial, epoch, idx.item)
                                .await?
                                .is_some()
                        {
                            saved.items[pos] = BatchItemResult::reject("operation_id_conflict");
                            write(&tr, &key, &saved)?;
                            tr.clear(&queue);
                            return Ok(false);
                        }
                        if path.drive_busy(&tr, serial, &child).await? {
                            return Ok(false);
                        }
                        match enqueue_task_at(&tr, serial, &child).await {
                            Err(error)
                                if matches!(error.domain(), CatalogError::ManagementQueueFull) =>
                            {
                                return Ok(false);
                            }
                            other => {
                                other?;
                            }
                        }
                        write(&tr, &binding_key, &binding)?;
                        // Handoff alone grants no gate. Keep the original capacity
                        // slot and expiry index until the child leaves queued.
                        saved.items[pos].reason = None;
                        saved.items[pos].state = BatchItemState::Dispatching;
                        write(&tr, &key, &saved)?;
                        Ok(true)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn drive_resolution_uses_current_mount_and_rechecks_each_attempt() {
    use super::super::tests::new_physical_library;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, domain, ns, route, claim) = new_physical_library(&catalog).await;
    let barcode = "T001L8";
    let drive = format!("DRV-{serial}");
    let identity = Uuid::new_v4();
    let map = catalog
        .mounted_home_fixture(ns, &serial, &drive, barcode, Uuid::new_v4(), true)
        .await;
    let mut inventory = json!({
        "library_serial":serial, "owner":claim.node, "round":claim.round,
        "observed_at":chrono::Utc::now().to_rfc3339(),
        "scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001",
        "num_of_slots":map.storage_count,"num_of_ieslots":map.ie_count,
        "slot_layout":{"storage_start":map.storage_start,"ie_start":map.ie_start},
        "move_map":map,
        "volumes":[{"barcode":barcode,"address":map.dt_start,"element_type":4,
            "medium_type":1,"source_address":null,"home_slot":null,"media_identity":identity}],
        "drives":[{"serial":drive,"address":map.dt_start,"barcode":barcode}]
    });
    let placements = std::collections::BTreeMap::from([(map.dt_start, [7; 24])]);
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &inventory, Some(&placements))
        .await
        .unwrap();
    let request = PrepareMoveBatch {
        management_domain: domain,
        request_id: Uuid::new_v4(),
        barcodes: vec![barcode.into()],
        location: "homeslot".into(),
        library: Some(serial.clone()),
        pool: None,
    };
    // A physically empty, disabled home must not be admitted as a new return.
    inventory["unavailable_storage"] = json!([map.storage_start]);
    inventory["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &inventory, Some(&placements))
        .await
        .unwrap();
    let tr = catalog.db.create_trx().unwrap();
    let unavailable = resolve(
        &MoveInventory::new(&tr, ns, &serial),
        barcode,
        &request,
        None,
        None,
        history::CheckMode::Admission,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(unavailable.reason.as_deref(), Some("home_unavailable"));
    let prepared = resolve(
        &MoveInventory::new(&tr, ns, &serial),
        barcode,
        &request,
        None,
        Some(map.storage_start),
        history::CheckMode::Execution,
    )
    .await
    .unwrap()
    .unwrap()
    .drive
    .unwrap();
    assert!(prepared.waiting_for_home(&tr, ns, &serial).await.unwrap());
    drop(tr);
    inventory["unavailable_storage"] = json!([]);
    inventory["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &inventory, Some(&placements))
        .await
        .unwrap();
    let tr = catalog.db.create_trx().unwrap();
    let first = resolve(
        &MoveInventory::new(&tr, ns, &serial),
        barcode,
        &request,
        None,
        Some(map.storage_start),
        history::CheckMode::Execution,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(first.reason, None);
    let mount = first.drive.unwrap().mount;
    assert_eq!(mount.media_identity, identity);
    assert_eq!(mount.generation.0, [7; 24]);
    library_observations::invalidate_element_placements(&tr, ns, &serial);
    let retry = resolve(
        &MoveInventory::new(&tr, ns, &serial),
        barcode,
        &request,
        None,
        Some(map.storage_start),
        history::CheckMode::Execution,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(retry.reason.as_deref(), Some("source_unverified"));
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn expired_queued_drive_returns_keep_the_same_terminal_reason() {
    use super::super::tests::physical_library_in;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let domain = Uuid::new_v4();
    for action in [
        "cancel",
        "failure",
        "sweep",
        "notification-corruption",
        "cancel-vs-sweep",
        "failure-vs-sweep",
        "cancel-before-deadline",
    ] {
        let (serial, _, ns, route, claim) = physical_library_in(&catalog, domain).await;
        let barcode = "T001L8";
        let drive = format!("DRV-{serial}");
        let map = catalog
            .mounted_home_fixture(ns, &serial, &drive, barcode, Uuid::new_v4(), true)
            .await;
        // Unassigned media can occupy a drive whose catalog owner is idle.
        let tr = catalog.db.create_trx().unwrap();
        let key = crate::managed_catalog::drive_ownership::owner_key(ns, &serial, &drive);
        let mut owner = crate::managed_catalog::drive_ownership::current(&tr, &key)
            .await
            .unwrap()
            .unwrap();
        owner.phase = crate::managed_catalog::drive_ownership::Phase::Idle;
        crate::managed_catalog::drive_ownership::store(&tr, &key, owner).unwrap();
        tr.commit().await.unwrap();
        let inventory = json!({
            "library_serial":serial, "owner":claim.node, "round":claim.round,
            "observed_at":chrono::Utc::now().to_rfc3339(),
            "scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001",
            "num_of_slots":map.storage_count,"num_of_ieslots":map.ie_count,
            "slot_layout":{"storage_start":map.storage_start,"ie_start":map.ie_start},
            "move_map":map,
            "volumes":[{"barcode":barcode,"address":map.dt_start,"element_type":4,
                "medium_type":1,"source_address":null,"home_slot":null,"media_identity":Uuid::new_v4()}],
            "drives":[{"serial":drive,"address":map.dt_start,"barcode":barcode}]
        });
        catalog
            .record_changer_inventory_sample(
                &serial,
                route,
                claim,
                &inventory,
                Some(&BTreeMap::from([(map.dt_start, [7; 24])])),
            )
            .await
            .unwrap();
        let request = PrepareMoveBatch {
            management_domain: domain,
            request_id: Uuid::new_v4(),
            barcodes: vec![barcode.into()],
            location: "homeslot".into(),
            library: Some(serial.clone()),
            pool: None,
        };
        let principal = Uuid::new_v4();
        let routes = BTreeMap::from([(serial.clone(), route)]);
        let preview = catalog
            .preview_move_batch(&routes, principal, &request)
            .await
            .unwrap();
        let prepared = catalog
            .prepare_move_batch(&routes, principal, &request, &preview, &BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(prepared["items"][0]["state"], "prepared", "{prepared}");
        let proofs = serde_json::from_value(prepared["source_proofs"].clone()).unwrap();
        let preview = catalog
            .preview_prepared_move_batch(principal, &request)
            .await
            .unwrap();
        let (accepted, _) = catalog
            .submit_move_batch(&routes, principal, &request, &preview, &proofs)
            .await
            .unwrap();
        assert_eq!(
            accepted["items"][0]["state"], "waiting_resource",
            "{accepted}"
        );
        let batch = Uuid::parse_str(
            accepted["batch_id"]
                .as_str()
                .unwrap()
                .strip_prefix("batch-")
                .unwrap(),
        )
        .unwrap();
        let operation: Uuid =
            serde_json::from_value(accepted["items"][0]["item_id"].clone()).unwrap();
        let key = accepted_key(domain, principal, batch);
        let tr = catalog.db.create_trx().unwrap();
        let saved: AcceptedBatch = read(&tr, &key).await.unwrap().unwrap();
        let order = saved.items[0].queue_order.unwrap();
        let path = saved.prepared.items[0].resolution.drive.clone().unwrap();
        drop(tr);
        assert!(
            catalog
                .try_queue_drive_return(route, &serial, claim, order, operation)
                .await
                .unwrap()
        );
        let tr = catalog.db.create_trx().unwrap();
        let mut saved: AcceptedBatch = read(&tr, &key).await.unwrap().unwrap();
        let binding_key = binding_key(&serial, operation);
        let mut binding: DriveReturnBinding = read(&tr, &binding_key).await.unwrap().unwrap();
        let child = path.request(&serial, binding.epoch, operation).unwrap();
        if action != "cancel-before-deadline" {
            saved.queue_deadline = chrono::Utc::now().timestamp() - 10;
            binding.queue_deadline = saved.queue_deadline;
            write(&tr, &key, &saved).unwrap();
            write(&tr, &binding_key, &binding).unwrap();
        }
        tr.commit().await.unwrap();
        match action {
            "cancel" | "cancel-before-deadline" => {
                catalog
                    .cancel_move_batch(domain, principal, batch, Some(operation))
                    .await
                    .unwrap();
            }
            "failure" => {
                catalog
                    .note_changer_move_failure(&serial, route, claim, &child, false, "准备失败")
                    .await
                    .unwrap();
            }
            "sweep" => {
                catalog
                    .expire_ie_waiters(route, &serial, claim, domain, false, None)
                    .await
                    .unwrap();
            }
            "notification-corruption" => {
                // write_task stages the child and its queue deletion before
                // appending the notification. Force that last step to fail.
                let mut notify = crate::managed_catalog::key(b'~');
                notify.extend_from_slice(ns.as_bytes());
                append_component(&mut notify, serial.as_bytes());
                notify.push(b'h');
                let task_key = identity_key(ns, &serial, b'o', child.epoch(), operation);
                let child_queue = identity_key(ns, &serial, b'q', child.epoch(), operation);
                let physical_queue = queue_key(&serial, order);
                let keys = [&task_key, &child_queue, &physical_queue, &key, &binding_key];
                let tr = catalog.db.create_trx().unwrap();
                let mut original = Vec::new();
                for key in keys {
                    original.push(tr.get(key, false).await.unwrap().unwrap().to_vec());
                }
                let head = tr.get(&notify, false).await.unwrap().unwrap().to_vec();
                tr.set(&notify, b"invalid notification head");
                tr.commit().await.unwrap();
                assert_eq!(
                    catalog
                        .expire_ie_waiters(route, &serial, claim, domain, false, None)
                        .await
                        .unwrap(),
                    (None, 1)
                );
                let tr = catalog.db.create_trx().unwrap();
                for (key, original) in keys.into_iter().zip(original) {
                    assert_eq!(
                        tr.get(key, false).await.unwrap().unwrap().as_ref(),
                        original.as_slice()
                    );
                }
                assert_eq!(
                    tr.get(&notify, false).await.unwrap().unwrap().as_ref(),
                    b"invalid notification head"
                );
                tr.set(&notify, &head);
                tr.commit().await.unwrap();
                assert_eq!(
                    catalog
                        .expire_ie_waiters(route, &serial, claim, domain, false, None)
                        .await
                        .unwrap(),
                    (None, 0)
                );
            }
            "cancel-vs-sweep" => {
                let (cancel, sweep) = tokio::join!(
                    catalog.cancel_move_batch(domain, principal, batch, Some(operation)),
                    catalog.expire_ie_waiters(route, &serial, claim, domain, false, None),
                );
                cancel.unwrap();
                sweep.unwrap();
            }
            "failure-vs-sweep" => {
                let (failure, sweep) = tokio::join!(
                    catalog.note_changer_move_failure(
                        &serial,
                        route,
                        claim,
                        &child,
                        false,
                        "准备失败"
                    ),
                    catalog.expire_ie_waiters(route, &serial, claim, domain, false, None),
                );
                failure.unwrap();
                sweep.unwrap();
            }
            _ => unreachable!(),
        }
        let tr = catalog.db.create_trx().unwrap();
        let task = read_task(&tr, &serial, &child).await.unwrap();
        assert!(
            tr.get(&queue_key(&serial, order), false)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            tr.get(
                &identity_key(ns, &serial, b'q', child.epoch(), operation),
                false
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(moves::pending_at(&tr, ns, &serial).await.unwrap().is_none());
        let receipt = catalog
            .get_move_batch(domain, principal, batch, Some(operation))
            .await
            .unwrap()
            .unwrap();
        if action == "cancel-before-deadline" {
            assert_eq!(task["status"], "cancelled", "{action}");
            assert_eq!(receipt["state"], "cancelled", "{action}");
        } else {
            assert_eq!(task["status"], "failed", "{action}: {task}");
            assert_eq!(
                task["result"]["reason"], "queue_deadline_exceeded",
                "{action}"
            );
            assert_eq!(task["result"]["effects"], "not_started", "{action}");
            assert_eq!(receipt["state"], "rejected", "{action}");
            assert_eq!(receipt["reason"], "queue_deadline_exceeded", "{action}");
        }
        let replay = catalog
            .cancel_move_batch(domain, principal, batch, Some(operation))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt, replay);
        let batch_receipt = catalog
            .get_move_batch(domain, principal, batch, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(batch_receipt["items"][0], receipt);
    }
}
