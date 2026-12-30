//! Reclaim input binds one assigned medium and explicit format consent.
//! A validated request is intent only; it never constitutes an erase proof.
use super::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

mod children;
mod copy_groups;
pub(in crate::managed_catalog) use copy_groups::PreparedGroupPins;
pub(in crate::managed_catalog) use copy_groups::isolation;
pub(crate) use copy_groups::{
    OriginalAttemptObservation, OriginalCheckpointContext, OriginalCheckpointPublication,
    OriginalObservationPermit, ReclaimCopyGroup, ReclaimCopyGroupAdmission, ReclaimCopyGroupChoice,
    ReclaimCopyGroupLimits, ReclaimCopyGroupSelection, ReclaimExecutionGate, ReclaimGroupExecution,
    ReclaimGroupMemberReadContext, ReclaimGroupObservation, ReclaimIndexAugmentation,
    ReclaimIndexIntent,
};
#[derive(Clone, Copy)]
pub(in crate::managed_catalog) enum ReclaimProtocolContext<'a> {
    Single,
    Group(&'a ReclaimGroupExecution),
}
pub(in crate::managed_catalog) fn group_stage_error(
    error: CatalogError,
    context: ReclaimProtocolContext<'_>,
) -> CatalogError {
    match context {
        ReclaimProtocolContext::Single => error,
        ReclaimProtocolContext::Group(_) => notifications::atomic_error(error),
    }
}
pub(in crate::managed_catalog) use copy_groups::require_index_checkpoint_at;
pub(in crate::managed_catalog) use copy_groups::require_index_publication_at;
pub(in crate::managed_catalog) use copy_groups::require_no_group_recovery_at;
pub(in crate::managed_catalog) use copy_groups::{
    GroupCoverageMode, GroupFileReference, GroupRetirementPins, group_member_coverage_at,
    group_member_coverage_in_at,
};
mod obsolete_copies;
mod prepared_cancel;
mod upload_retry;
pub(crate) use children::RetainedLedgerAuthority;
pub(super) use children::{
    ordinary_write_pool_at, require_write_group_lane_at, require_write_group_member_at,
    write_group_member_has_reclaim_identity,
};
pub(in crate::managed_catalog) use children::{
    require_intent_at, require_intent_in, require_receipt_at, require_receipt_in,
    require_request_at, require_request_in,
};
pub use obsolete_copies::ReclaimObsoleteProgress;
mod walk;
pub use walk::{ReclaimFile, ReclaimWalk};
mod recovery;
mod retirement;
pub use retirement::ReclaimBodyDestination;
mod destination_history;
mod history_hints;
pub(crate) use destination_history::DestinationHistoryContext;
mod source;
pub(in crate::managed_catalog) use source::require_publication_at as require_metadata_publication_at;
pub use source::{
    ReclaimCoverageProgress, ReclaimDataProgress, ReclaimFileMetadata, ReclaimFormatSourceEvidence,
    ReclaimMetadataAdmission, ReclaimMetadataCheckpointEvidence, ReclaimMetadataCommitEvidence,
    ReclaimMetadataDiscardObservation, ReclaimMetadataDonorContext, ReclaimMetadataDonorEvidence,
    ReclaimMetadataInput, ReclaimMetadataObservation, ReclaimMetadataObservationKind,
    ReclaimMetadataPlan, ReclaimMetadataProgress, ReclaimMetadataPublication,
    ReclaimMetadataRecoveryEvidence, ReclaimMetadataRecoveryKind, ReclaimMetadataResolution,
    ReclaimMetadataSourceReplanContext, ReclaimMetadataSourceReplanEvidence,
    ReclaimMetadataTailEvidence, ReclaimMetadataUnwrittenEvidence, ReclaimMetadataWrite,
    ReclaimNodeDestination, ReclaimNodeMetadata, ReclaimNodeReadRequest, ReclaimRawReadContext,
    ReclaimRawSourceRead, ReclaimReadSource, ReclaimSourceInventory, ReclaimSourceNode,
    ReclaimSourceNodeKind, ReclaimSourceProgress, ReclaimSourceRead,
};
pub(crate) use source::{ReclaimGroupOnlyDraft, ReclaimGroupOnlyQualification};
pub(in crate::managed_catalog) use source::{
    require_resolution_at as require_metadata_resolution_at,
    require_resolution_commit_at as require_metadata_resolution_commit_at,
};

mod managed_task;
mod upload_recovery;

pub(super) use managed_task::{cancel_reserved_management_at, management_progress_at};

pub(in crate::managed_catalog) mod drive_pair;
pub(crate) use drive_pair::{DriveReclaimWork, ReclaimPairClaim};
mod format;
mod layout;
mod mechanics;
pub use format::{
    ReclaimFormatAdmission, ReclaimFormatCommitEvidence, ReclaimFormatHomeEvidence,
    ReclaimFormatPlan, ReclaimFormatResult, ReclaimFormatRetryEvidence,
};
pub(super) use layout::require_idle_at as require_layout_idle_at;
pub(in crate::managed_catalog) use layout::require_read_lane_at;
pub use layout::{ReclaimDriveBinding, ReclaimLayout, ReclaimLayoutEvidence};
pub(super) use mechanics::require_idle_at as require_media_idle_at;
pub use mechanics::{
    ReclaimMediaAction, ReclaimMediaCommand, ReclaimMediaObservation, ReclaimMediaPlan,
    ReclaimMediaPreparation,
};

pub(super) async fn require_resources_idle_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    overlaps: impl Fn(&str, u16) -> bool,
) -> Result<()> {
    if let Some(raw) = tr.get(&layout::gate(ns, serial), false).await? {
        let layout = ReclaimLayout::decode(&raw)?;
        if [&layout.source, &layout.destination]
            .iter()
            .any(|binding| overlaps(&binding.drive_serial, binding.home))
        {
            return Err(CatalogError::PoolBusy);
        }
    }
    if let Some(raw) = tr.get(&mechanics::gate(ns, serial), false).await? {
        let command = ReclaimMediaCommand::decode(&raw)?;
        if overlaps(&command.plan().drive_serial, command.plan().home) {
            return Err(CatalogError::PoolBusy);
        }
    }
    Ok(())
}

fn domain(ns: Uuid, kind: u8) -> Vec<u8> {
    let mut key = management::prefix(ns, b'R');
    key.push(kind);
    key
}
pub(super) fn gate_key(ns: Uuid, pool: Uuid) -> Vec<u8> {
    let mut key = domain(ns, b'p');
    key.extend_from_slice(pool.as_bytes());
    key
}

/// An owner-fenced reservation, not permission to format the source medium.
/// No physical operation is performed by the reservation kernel.
#[derive(Clone, Debug)]
pub struct ReclaimReservation {
    intent: Value,
    route: ActiveLibraryRoute,
}

impl ReclaimReservation {
    // A drive-pair epoch is never a whole-library owner. Recheck both live
    // claims and the exact parent journal before accepting the original header.
    pub(in crate::managed_catalog) async fn require_checkpoint_owner_at(
        &self,
        tr: &Transaction,
        owner: u64,
    ) -> Result<()> {
        let parent = record_at(tr, self, owner).await?;
        if parent["owner_epoch"] != owner {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(())
    }

    pub fn intent(&self) -> &Value {
        &self.intent
    }
    pub fn spec(&self) -> ReclaimSpec {
        ReclaimSpec::parse(&self.intent["change"]).expect("validated reclaim identity")
    }
    pub(crate) fn groups_archive_root(&self) -> bool {
        self.intent["group_index_protocol"] == 3
    }
    pub(crate) fn namespace(&self) -> Uuid {
        self.route.route.namespace
    }
    pub(crate) fn serial(&self) -> &str {
        self.intent["library"].as_str().expect("validated library")
    }
    fn fingerprint(&self) -> String {
        format!("{:x}", Sha256::digest(self.intent.to_string().as_bytes()))
    }
    fn journal_key(&self) -> Vec<u8> {
        let mut key = domain(self.namespace(), b'j');
        key.extend_from_slice(
            &self.intent["epoch"]
                .as_u64()
                .expect("validated epoch")
                .to_be_bytes(),
        );
        key.extend_from_slice(
            Uuid::parse_str(
                self.intent["operation"]
                    .as_str()
                    .expect("validated operation"),
            )
            .expect("validated operation")
            .as_bytes(),
        );
        key
    }
    fn token(&self) -> Value {
        json!({"version":1,"namespace":self.namespace().to_string(),"library":self.serial(),"pool":self.intent["change"]["pool"],"epoch":self.intent["epoch"],"operation":self.intent["operation"],"fingerprint":self.fingerprint()})
    }
}

fn decode(raw: &[u8]) -> Result<Value> {
    let value: Value =
        serde_json::from_slice(raw).map_err(|_| CatalogError::Corrupt("回收检查点 JSON 损坏"))?;
    if value.to_string().as_bytes() != raw || raw.len() > 90_000 {
        return Err(CatalogError::Corrupt("回收检查点非规范编码或过大"));
    }
    Ok(value)
}

// A pool with an unrecognised or partially written fence is never writable.
async fn pool_gate_at(tr: &Transaction, ns: Uuid, pool: Uuid) -> Result<Option<Value>> {
    let Some(raw) = tr.get(&gate_key(ns, pool), false).await? else {
        return Ok(None);
    };
    let token = decode(&raw)?;
    let fields = [
        "version",
        "namespace",
        "library",
        "pool",
        "epoch",
        "operation",
        "fingerprint",
    ];
    if token["version"] != 1
        || token["namespace"] != ns.to_string()
        || token["pool"] != pool.to_string()
        || !token.as_object().is_some_and(|map| {
            map.len() == fields.len() && map.keys().all(|k| fields.contains(&k.as_str()))
        })
        || !token["epoch"].as_u64().is_some_and(|n| n > 0)
        || !token["operation"]
            .as_str()
            .is_some_and(|s| Uuid::parse_str(s).is_ok_and(|id| !id.is_nil() && id.to_string() == s))
        || !token["library"]
            .as_str()
            .is_some_and(|s| validate_physical_serial(s).is_ok())
        || !token["fingerprint"].as_str().is_some_and(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
    {
        return Err(CatalogError::Corrupt("回收池写屏障身份或格式损坏"));
    }
    Ok(Some(token))
}

pub(super) async fn require_metadata_copy_idle_at(
    tr: &Transaction,
    ns: Uuid,
    pool: Uuid,
) -> Result<()> {
    if let Some(token) = pool_gate_at(tr, ns, pool).await? {
        let mut key = domain(ns, b'A');
        key.extend_from_slice(
            &token["epoch"]
                .as_u64()
                .expect("validated epoch")
                .to_be_bytes(),
        );
        key.extend_from_slice(
            Uuid::parse_str(token["operation"].as_str().expect("validated operation"))
                .expect("validated UUID")
                .as_bytes(),
        );
        if tr.get(&key, false).await?.is_some() {
            return Err(CatalogError::PoolBusy);
        }
        // Sealed child inputs remain readable while the original format goal
        // is verified. They must never authorize another data write then.
        key[domain(ns, b'A').len() - 1] = b'j';
        let parent = decode(
            &tr.get(&key, false)
                .await?
                .ok_or(CatalogError::Corrupt("回收池屏障缺少原父任务"))?,
        )?;
        if parent["fingerprint"] != token["fingerprint"] {
            return Err(CatalogError::Corrupt("回收写屏障与原父任务不同"));
        }
        if parent["phase"] == "reformatting" {
            return Err(CatalogError::PoolBusy);
        }
    }
    Ok(())
}

/// Preserve all unrelated pool/device interlocks while allowing this exact
/// parent's own fixed layout. This never grants a new write or erase attempt.
async fn require_reclaim_file_path(
    tr: &Transaction,
    reservation: &ReclaimReservation,
    owner: u64,
    components: &[&[u8]],
) -> Result<()> {
    if components.first().copied() != Some(reservation.spec().pool().to_string().as_bytes()) {
        return Err(CatalogError::Invalid("回收文件路径与原池不同"));
    }
    let state = record_at(tr, reservation, owner).await?;
    if !matches!(state["phase"].as_str(), Some("reserved" | "copying")) {
        return Err(CatalogError::Invalid("原回收任务不可继续访问文件"));
    }
    require_parent_pool_at(tr, reservation).await
}

async fn require_parent_pool_at(tr: &Transaction, reservation: &ReclaimReservation) -> Result<()> {
    let ns = reservation.namespace();
    let pool = reservation.spec().pool();
    replicated_pools::require_reclaim_at(tr, ns, pool, reservation.spec().unassign()).await?;
    tape_import::require_pool_readable(tr, ns, pool).await?;
    if fs_node_tasks::held_task_at(tr, ns, pool).await?.is_some() {
        return Err(CatalogError::PoolBusy);
    }
    mechanics::require_parent_idle_at(tr, reservation).await?;
    layout::at(tr, reservation).await?;
    if tr
        .get(
            &native_device::library_gate(ns, reservation.serial()),
            false,
        )
        .await?
        .is_some()
        || automatic_media::pending_at(tr, ns, reservation.serial())
            .await?
            .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn require_pool_write_at(
    tr: &Transaction,
    ns: Uuid,
    pool: Uuid,
) -> Result<()> {
    if pool_gate_at(tr, ns, pool).await?.is_some() {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

/// The derived intent is immutable; client ManagementRequest remains v1.
fn validate_parent_intent(intent: &Value) -> Result<ReclaimSpec> {
    let fields = [
        "version",
        "library",
        "namespace",
        "epoch",
        "operation",
        "change",
        "scan",
        "scan_generation",
        "index",
    ];
    let group_protocol = intent.get("group_index_protocol");
    if !intent.as_object().is_some_and(|m| {
        m.len() == fields.len() + usize::from(group_protocol.is_some())
            && fields.iter().all(|key| m.contains_key(*key))
    }) || !matches!(intent["version"].as_u64(), Some(1 | 2))
        || group_protocol.is_some_and(|value| value.as_u64() != Some(3))
        || !intent["epoch"].as_u64().is_some_and(|epoch| epoch > 0)
        || !intent["scan_generation"]
            .as_u64()
            .is_some_and(|generation| generation > 0)
    {
        return Err(CatalogError::Corrupt("回收原父意图协议或字段无效"));
    }
    validate_physical_serial(
        intent["library"]
            .as_str()
            .ok_or(CatalogError::Corrupt("回收原library无效"))?,
    )?;
    for field in ["namespace", "operation", "scan"] {
        node_mutation::id(
            intent[field]
                .as_str()
                .ok_or(CatalogError::Corrupt("回收原UUID无效"))?,
        )?;
    }
    let spec = ReclaimSpec::parse(&intent["change"])?;
    if spec.group_only() && intent["version"] != 2 || group_protocol.is_some() && !spec.group_only()
    {
        return Err(CatalogError::Corrupt(
            "group-only原父任务必须使用已保存v2协议",
        ));
    }
    let index: Vec<u8> = serde_json::from_value(intent["index"].clone())
        .map_err(|_| CatalogError::Corrupt("回收原索引编码无效"))?;
    active_volume::decode_index(spec.volume(), &index)?;
    Ok(spec)
}
fn parent_journal_key(ns: Uuid, epoch: u64, operation: Uuid) -> Vec<u8> {
    let mut key = domain(ns, b'j');
    key.extend_from_slice(&epoch.to_be_bytes());
    key.extend_from_slice(operation.as_bytes());
    key
}
async fn record_at(
    tr: &Transaction,
    reservation: &ReclaimReservation,
    owner: u64,
) -> Result<Value> {
    validate_parent_intent(&reservation.intent)?;
    drive_pair::require_execution_at(tr, reservation, owner).await?;
    record_with_current_claim_at(tr, reservation).await
}

async fn record_with_current_claim_at(
    tr: &Transaction,
    reservation: &ReclaimReservation,
) -> Result<Value> {
    validate_parent_intent(&reservation.intent)?;
    let value = decode(
        &tr.get(&reservation.journal_key(), false)
            .await?
            .ok_or(CatalogError::Incomplete)?,
    )?;
    let fields = [
        "version",
        "intent",
        "fingerprint",
        "owner_epoch",
        "phase",
        "children",
    ];
    if value["version"] != 1
        || value["intent"] != reservation.intent
        || value["fingerprint"] != reservation.fingerprint()
        || !matches!(
            (value["phase"].as_str(), value["children"].as_u64()),
            (Some("reserved"), Some(0)) | (Some("copying" | "reformatting"), Some(_))
        )
        || !value.as_object().is_some_and(|map| {
            map.len() == fields.len() && map.keys().all(|k| fields.contains(&k.as_str()))
        })
        || !value["owner_epoch"].as_u64().is_some_and(|n| n > 0)
        || tr
            .get(
                &gate_key(reservation.namespace(), reservation.spec().pool),
                false,
            )
            .await?
            .as_deref()
            != Some(reservation.token().to_string().as_bytes())
    {
        return Err(CatalogError::Corrupt("回收预留与池屏障不一致"));
    }
    management::exclusion::LibraryTaskClaim::for_reclaim(&reservation.token())?
        .require_owned(tr)
        .await?;
    walk::require_protocol_at(tr, reservation).await?;
    Ok(value)
}

async fn require_deferred_layout_at(
    tr: &Transaction,
    source: &reservation::DeferredBodySource,
) -> Result<(crate::managed_catalog::body_layouts::CopyLayoutBinding, u64)> {
    use crate::managed_catalog::body_layouts;
    // An immutable publication does not prove that the replacement
    // still has its canonical GET layout and is safe to serve.
    let binding =
        body_layouts::deferred_layout_at(tr, source, body_layouts::DeferredLayoutAction::Require)
            .await?;
    body_layouts::require_copy_not_quarantined_at(tr, &binding).await?;
    // A rename or attribute update has its own version-bound Range
    // pages. The settled group's proof covers only the original ones.
    if source.inherited_copy.is_some() {
        body_layouts::load_deferred_digests_at(tr, &binding).await?;
    }
    let generation = Box::pin(source.require_reclaim_checkpoint_at(tr)).await?;
    Ok((binding, generation))
}

async fn source_state_at(
    tr: &Transaction,
    reservation: &ReclaimReservation,
) -> Result<(VolumeScan, ActiveIndexIdentity)> {
    let spec = reservation.spec();
    let assignment = ManagedCatalog::verified_assignment(tr, reservation.serial(), spec.barcode())
        .await?
        .ok_or(CatalogError::Incomplete)?;
    spec.require_assignment(&assignment, reservation.namespace(), reservation.serial())?;
    let (scan, index) = active_volume::observed_at(tr, reservation.serial(), spec.volume).await?;
    let mut encoded = Vec::new();
    active_volume::encode_index(&mut encoded, index);
    if reservation.intent["scan"] != scan.id.to_string()
        || reservation.intent["scan_generation"] != scan.generation
        || reservation.intent["index"] != json!(encoded)
    {
        return Err(CatalogError::Invalid("回收源索引在封存后改变"));
    }
    Ok((scan, index))
}

async fn reserve_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    owner: u64,
    epoch: u64,
    operation: Uuid,
    spec: &ReclaimSpec,
) -> Result<ReclaimReservation> {
    reserve_at_version(
        tr,
        serial,
        route,
        ReclaimStarter::Library(owner),
        (epoch, operation),
        spec,
        1,
    )
    .await
}

#[derive(Clone, Copy)]
enum ReclaimStarter {
    Library(u64),
    Changer(DeviceClaim),
}

impl ReclaimStarter {
    fn epoch(self) -> u64 {
        match self {
            Self::Library(owner) => owner,
            Self::Changer(claim) => claim.round,
        }
    }

    async fn namespace(
        self,
        tr: &Transaction,
        serial: &str,
        route: ActiveLibraryRoute,
    ) -> Result<Uuid> {
        match self {
            Self::Library(owner) => {
                routing::require_runtime_active_owner(tr, serial, route, owner).await
            }
            Self::Changer(claim) => {
                let ns = routing::require_drive_ha_namespace(tr, serial, route).await?;
                management::rescan::require_changer_inflight_at(tr, ns, serial, claim).await?;
                Ok(ns)
            }
        }
    }
}

async fn reserve_at_version(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    starter: ReclaimStarter,
    identity: (u64, Uuid),
    spec: &ReclaimSpec,
    fresh_version: u8,
) -> Result<ReclaimReservation> {
    let (epoch, operation) = identity;
    let owner = starter.epoch();
    if !matches!(fresh_version, 1 | 2) {
        return Err(CatalogError::Invalid("回收fresh协议无效"));
    }
    let ns = starter.namespace(tr, serial, route).await?;
    if matches!(starter, ReclaimStarter::Changer(_))
        && (drive_ownership::recall::pending(tr, ns, serial)
            .await?
            .is_some()
            || management::moves::pending_at(tr, ns, serial)
                .await?
                .is_some())
    {
        return Err(CatalogError::PoolBusy);
    }
    logical_libraries::require_pool_scope_at(tr, ns, serial, spec.pool, spec.logical_library)
        .await?;
    // Restore the saved protocol/index before looking at today's scan. A retry
    // cannot upgrade a child0/no-walk v1 or manufacture a new identity for v2.
    if let Some(raw) = tr
        .get(&parent_journal_key(ns, epoch, operation), false)
        .await?
    {
        let saved = decode(&raw)?;
        let intent = saved["intent"].clone();
        let saved_spec = validate_parent_intent(&intent)?;
        if intent["library"] != serial
            || intent["namespace"] != ns.to_string()
            || intent["epoch"] != epoch
            || intent["operation"] != operation.to_string()
            || saved_spec.to_json() != spec.to_json()
        {
            return Err(CatalogError::Invalid("回收重放改变原请求身份"));
        }
        let reservation = ReclaimReservation { route, intent };
        if reservation.intent()["version"] == 2 {
            copy_groups::group_layout_marker_at(tr, &reservation).await?;
        }
        let mut value = record_with_current_claim_at(tr, &reservation).await?;
        if value["owner_epoch"]
            .as_u64()
            .is_none_or(|saved| saved > owner)
        {
            return Err(CatalogError::OwnerFenced);
        }
        source_state_at(tr, &reservation).await?;
        value["owner_epoch"] = json!(owner);
        tr.set(&reservation.journal_key(), value.to_string().as_bytes());
        return Ok(reservation);
    }
    require_pool_library(tr, ns, spec.pool, serial).await?;
    let assignment = ManagedCatalog::verified_assignment(tr, serial, &spec.barcode)
        .await?
        .ok_or(CatalogError::Invalid("回收源磁带已无池归属"))?;
    spec.require_assignment(&assignment, ns, serial)?;
    let (scan, index) = active_volume::observed_at(tr, serial, spec.volume).await?;
    let mut index_bytes = Vec::new();
    active_volume::encode_index(&mut index_bytes, index);
    let grouped_root = spec.group_only() && fresh_version == 1;
    let fresh_version = if spec.group_only() { 2 } else { fresh_version };
    let mut intent = json!({"version":fresh_version,"library":serial,"namespace":ns.to_string(),"epoch":epoch,"operation":operation.to_string(),"change":spec.to_json(),"scan":scan.id.to_string(),"scan_generation":scan.generation,"index":index_bytes});
    if grouped_root {
        intent["group_index_protocol"] = json!(3);
    }
    let reservation = ReclaimReservation { route, intent };
    let window = management::window(tr, ns).await?;
    if epoch != window.accepting {
        return Err(CatalogError::Invalid("回收管理请求代次已关闭"));
    }
    replicated_pools::require_reclaim_at(tr, ns, spec.pool, spec.unassign()).await?;
    match starter {
        ReclaimStarter::Library(_) => require_pool_mutation_barriers_at(tr, ns, spec.pool).await?,
        ReclaimStarter::Changer(_) => {
            fs_node_tasks::require_pool_mutation_barriers_in(tr, ns, spec.pool, true).await?
        }
    }
    require_pool_write_at(tr, ns, spec.pool).await?;
    management::exclusion::require_available_at(tr, ns, serial).await?;
    let claim = management::exclusion::LibraryTaskClaim::for_reclaim(&reservation.token())?;
    if requests::has_namespace_holds(tr, ns).await?
        || active_volume::recovery_active(tr, spec.volume).await?
    {
        return Err(CatalogError::PoolBusy);
    }
    let group_walk = if fresh_version == 2 {
        copy_groups::initialize_layout_at(tr, &reservation).await?;
        copy_groups::require_no_unsettled_at(tr, &reservation).await?;
        Some(walk::prepare_initial_group_at(tr, &reservation).await?)
    } else {
        None
    };
    let value = json!({"version":1,"intent":reservation.intent,"fingerprint":reservation.fingerprint(),"owner_epoch":owner,"phase":"reserved","children":0});
    tr.set(&reservation.journal_key(), value.to_string().as_bytes());
    tr.set(
        &gate_key(ns, spec.pool),
        reservation.token().to_string().as_bytes(),
    );
    if let Some((key, raw)) = group_walk {
        tr.set(&key, &raw);
    }
    claim.acquire(tr);
    Ok(reservation)
}

impl ManagedCatalog {
    /// Reserve only after current ownership, the original assignment and every
    /// older namespace hold have been proved. The source index is captured in
    /// the same transaction. A retry claims the same immutable reservation.
    #[allow(clippy::too_many_arguments)]
    pub async fn reserve_reclaim_pool(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        epoch: u64,
        operation: Uuid,
        spec: &ReclaimSpec,
    ) -> Result<ReclaimReservation> {
        validate_physical_serial(serial)?;
        let spec = ReclaimSpec::parse(&spec.to_json())?;
        if epoch == 0 || operation.is_nil() {
            return Err(CatalogError::Invalid("回收预留请求身份无效"));
        }
        self.db
            .run(|tr, _| {
                let spec = &spec;
                Box::pin(async move {
                    requests::retry_result(
                        reserve_at(&tr, serial, route, owner, epoch, operation, spec).await,
                    )
                })
            })
            .await?
    }

    pub(crate) async fn resolve_reclaim_file(
        &self,
        reservation: &ReclaimReservation,
        owner: u64,
        full_path: &[u8],
    ) -> Result<Option<ResolvedPath>> {
        let tr = self.db.create_trx()?;
        let components = lookup::path_components(full_path)?;
        require_reclaim_file_path(&tr, reservation, owner, &components).await?;
        lookup::resolve_active_path_at(&tr, reservation.namespace(), components).await
    }

    pub(crate) async fn resolve_reclaim_file_source(
        &self,
        reservation: &ReclaimReservation,
        owner: u64,
        full_path: &[u8],
    ) -> Result<Option<ActiveReadSource>> {
        let tr = self.db.create_trx()?;
        let components = lookup::path_components(full_path)?;
        require_reclaim_file_path(&tr, reservation, owner, &components).await?;
        let Some(resolved) =
            lookup::resolve_active_path_at(&tr, reservation.namespace(), components).await?
        else {
            return Ok(None);
        };
        if !matches!(&resolved, ResolvedPath::File { placement, .. }
            if placement.pool_id == reservation.spec().pool())
        {
            return Err(CatalogError::Invalid("回收文件不属于原底层池"));
        }
        let read = lookup::read_source_at(&tr, reservation.serial(), full_path, resolved).await?;
        if matches!(read.copy().origin, CopyOrigin::DeferredBody { .. }) {
            let binding = read.layout_binding().ok_or(CatalogError::Incomplete)?;
            crate::managed_catalog::body_layouts::require_copy_not_quarantined_at(&tr, binding)
                .await?;
        }
        Ok(Some(read))
    }

    pub async fn reserved_reclaim_status(
        &self,
        reservation: &ReclaimReservation,
        owner: u64,
    ) -> Result<Value> {
        let tr = self.db.create_trx()?;
        if !volume_write_binding::is_drive_epoch(owner) {
            routing::require_runtime_active_owner(
                &tr,
                reservation.serial(),
                reservation.route,
                owner,
            )
            .await?;
        } else {
            routing::require_drive_ha_namespace(&tr, reservation.serial(), reservation.route)
                .await?;
        }
        if let Some(result) = format::result_at(&tr, reservation).await? {
            return Ok(result.value());
        }
        let value = record_at(&tr, reservation, owner).await?;
        if value["owner_epoch"] != owner {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(value)
    }

    /// This kernel can release only a reservation which has admitted no child
    /// work. Later copy/format phases require their own durable outcome proofs.
    pub async fn release_reserved_reclaim(
        &self,
        reservation: &ReclaimReservation,
        owner: u64,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        routing::require_runtime_active_owner(
                            &tr,
                            reservation.serial(),
                            reservation.route,
                            owner,
                        )
                        .await?;
                        isolation::require_settled_disposition_at(&tr, reservation).await?;
                        if management::has_task_at(
                            &tr,
                            reservation.namespace(),
                            reservation.serial(),
                            reservation.intent["epoch"]
                                .as_u64()
                                .expect("validated epoch"),
                            Uuid::parse_str(
                                reservation.intent["operation"]
                                    .as_str()
                                    .expect("validated operation"),
                            )
                            .expect("validated operation"),
                        )
                        .await?
                        {
                            return Err(CatalogError::Invalid(
                                "管理 reclaim 的父检查点须与原异步回执一起结清",
                            ));
                        }
                        let journal = tr.get(&reservation.journal_key(), false).await?;
                        let gate = tr
                            .get(
                                &gate_key(reservation.namespace(), reservation.spec().pool),
                                false,
                            )
                            .await?;
                        if journal.is_none() && gate.is_none() {
                            return management::exclusion::LibraryTaskClaim::for_reclaim(
                                &reservation.token(),
                            )?
                            .require_released(&tr)
                            .await;
                        }
                        let value = record_at(&tr, reservation, owner).await?;
                        if value["owner_epoch"] != owner {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if value["phase"] != "reserved" || value["children"] != 0 {
                            return Err(CatalogError::PoolBusy);
                        }
                        source::require_metadata_idle_at(&tr, reservation).await?;
                        mechanics::require_parent_idle_at(&tr, reservation).await?;
                        layout::at(&tr, reservation).await?;
                        let claim = management::exclusion::LibraryTaskClaim::for_reclaim(
                            &reservation.token(),
                        )?;
                        copy_groups::require_no_unsettled_at(&tr, reservation).await?;
                        destination_history::clear_parent_at(&tr, reservation, owner).await?;
                        walk::clear_reserved_at(&tr, reservation).await?;
                        source::clear_reserved_at(&tr, reservation);
                        mechanics::clear_finished_at(&tr, reservation);
                        layout::clear_at(&tr, reservation);
                        managed_task::clear_dependency_at(&tr, reservation);
                        tr.clear(&gate_key(reservation.namespace(), reservation.spec().pool));
                        tr.clear(&reservation.journal_key());
                        claim.release(&tr);
                        Ok(())
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReclaimSpec {
    pool: Uuid,
    logical_library: Option<Uuid>,
    barcode: String,
    volume: Uuid,
    revision: u64,
    unassign: bool,
    group_only: bool,
}

impl ReclaimSpec {
    pub fn pool(&self) -> Uuid {
        self.pool
    }
    pub fn logical_library(&self) -> Option<Uuid> {
        self.logical_library
    }
    pub fn barcode(&self) -> &str {
        &self.barcode
    }
    pub fn volume(&self) -> Uuid {
        self.volume
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn unassign(&self) -> bool {
        self.unassign
    }
    /// Explicit bounded benchmark mode; absence retains the original v1 path.
    pub fn group_only(&self) -> bool {
        self.group_only
    }

    pub fn parse(value: &Value) -> Result<Self> {
        const FIELDS: &[&str] = &[
            "kind",
            "pool",
            "barcode",
            "volume",
            "revision",
            "confirm_format",
            "unassign",
        ];
        let scoped = value.get("logical_library").is_some();
        let group_only = value.get("mode").is_some();
        if !value.as_object().is_some_and(|fields| {
            fields.len() == FIELDS.len() + usize::from(scoped) + usize::from(group_only)
                && FIELDS.iter().all(|key| fields.contains_key(*key))
                && (!group_only || value["mode"] == "group-only")
        }) || value["kind"] != "media-reclaim"
            || value["confirm_format"] != true
            || !value["unassign"].is_boolean()
        {
            return Err(CatalogError::Invalid(
                "回收须固定完整原请求、显式确认格式化及 unassign 布尔值",
            ));
        }
        let id = |field: &str| {
            value[field]
                .as_str()
                .and_then(|text| {
                    Uuid::parse_str(text)
                        .ok()
                        .filter(|id| !id.is_nil() && id.to_string() == text)
                })
                .ok_or(CatalogError::Invalid("回收池/卷 UUID 无效或不规范"))
        };
        let barcode = value["barcode"]
            .as_str()
            .ok_or(CatalogError::Invalid("回收须指定原条码"))?;
        validate_barcode(barcode)?;
        let revision = value["revision"]
            .as_u64()
            .filter(|revision| *revision > 0)
            .ok_or(CatalogError::Invalid("回收须固定磁带原策略修订号"))?;
        Ok(Self {
            pool: id("pool")?,
            logical_library: scoped.then(|| id("logical_library")).transpose()?,
            barcode: barcode.to_owned(),
            volume: id("volume")?,
            revision,
            unassign: value["unassign"].as_bool().expect("validated boolean"),
            group_only,
        })
    }

    pub fn to_json(&self) -> Value {
        let mut value = json!({"kind":"media-reclaim","pool":self.pool.to_string(),"barcode":self.barcode,
            "volume":self.volume.to_string(),"revision":self.revision,"confirm_format":true,"unassign":self.unassign});
        if self.group_only {
            value["mode"] = json!("group-only");
        }
        if let Some(logical) = self.logical_library {
            value["logical_library"] = json!(logical);
        }
        value
    }

    pub fn require_assignment(
        &self,
        assignment: &TapeAssignment,
        ns: Uuid,
        serial: &str,
    ) -> Result<()> {
        if assignment.namespace != ns
            || assignment.library_serial != serial
            || assignment.pool_id != self.pool
            || assignment.barcode != self.barcode
            || assignment.volume_id != Some(self.volume)
            || assignment.revision != self.revision
        {
            return Err(CatalogError::Invalid(
                "回收原磁带的归属、卷或策略修订号已改变",
            ));
        }
        if !assignment.allows_io() {
            return Err(CatalogError::MediaUnavailable);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    include!("../reclaim_group_only_mode_tests.rs");

    fn request() -> Value {
        json!({"kind":"media-reclaim","pool":Uuid::new_v4().to_string(),"barcode":"RECLAIML8",
            "volume":Uuid::new_v4().to_string(),"revision":3,"confirm_format":true,"unassign":false})
    }

    #[test]
    fn reclaim_requires_explicit_consent_and_complete_original_identity() {
        let original = request();
        assert_eq!(ReclaimSpec::parse(&original).unwrap().to_json(), original);
        for field in [
            "kind",
            "pool",
            "barcode",
            "volume",
            "revision",
            "confirm_format",
            "unassign",
        ] {
            let mut bad = original.clone();
            bad.as_object_mut().unwrap().remove(field);
            assert!(ReclaimSpec::parse(&bad).is_err(), "missing {field}");
        }
        for (field, value) in [
            ("confirm_format", json!(false)),
            ("confirm_format", json!("true")),
            ("unassign", Value::Null),
            ("revision", json!(0)),
            ("revision", json!(-1)),
            ("pool", json!(Uuid::nil().to_string())),
            ("volume", json!(Uuid::new_v4().simple().to_string())),
            ("barcode", json!("bad/name")),
            ("extra", json!(true)),
        ] {
            let mut bad = original.clone();
            bad[field] = value;
            assert!(ReclaimSpec::parse(&bad).is_err(), "invalid {field}");
        }
    }

    #[test]
    fn reclaim_original_assignment_cannot_follow_rebinding_or_policy_changes() {
        let spec = ReclaimSpec::parse(&request()).unwrap();
        let ns = Uuid::new_v4();
        let assignment = TapeAssignment {
            namespace: ns,
            library_serial: "LIB".into(),
            pool_id: spec.pool,
            barcode: spec.barcode.clone(),
            volume_id: Some(spec.volume),
            revision: spec.revision,
            online: true,
            blacklisted: false,
        };
        spec.require_assignment(&assignment, ns, "LIB").unwrap();
        for field in 0..8 {
            let mut changed = assignment.clone();
            match field {
                0 => changed.namespace = Uuid::new_v4(),
                1 => changed.library_serial = "OTHER".into(),
                2 => changed.pool_id = Uuid::new_v4(),
                3 => changed.barcode = "OTHER0L8".into(),
                4 => changed.volume_id = Some(Uuid::new_v4()),
                5 => changed.revision += 1,
                6 => changed.online = false,
                7 => changed.blacklisted = true,
                _ => unreachable!(),
            }
            assert!(spec.require_assignment(&changed, ns, "LIB").is_err());
        }
    }
}
