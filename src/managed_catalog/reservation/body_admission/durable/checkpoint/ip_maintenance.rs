//! A volume's settled incremental debt is cleared by a separately sealed
//! Full DP and IP checkpoint. There is no new body or file-count change.
use super::*;

#[cfg(test)]
static CONFLICT_IP_SEAL: std::sync::Mutex<std::collections::BTreeSet<Uuid>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

#[cfg(test)]
impl ManagedCatalog {
    pub(crate) fn fixture_conflict_ip_seal(&self, volume: Uuid) {
        assert!(CONFLICT_IP_SEAL.lock().unwrap().insert(volume));
    }
}

// Old readers must refuse a sealed plan that can precede the first
// physical label read. V3 remains readable and is never upgraded on retry.
const FIXED_PAGED_IP: u8 = 5;
// Older nodes must not replay an attempt sealed before the old IP was read.
const WRITER_HOME: u8 = 6;
// The original ordinary body members, not a paged leader, prove the
// record size for this same-generation copy sealed before either label.
const ORDINARY_HOME_IP: u8 = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlanProof {
    Standard,
    FixedPaged,
    WriterHome([u8; 32]),
    OrdinaryHome,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MaintenancePlan {
    proof: PlanProof,
    operation: Uuid,
    namespace: Uuid,
    scan: Uuid,
    file_count: u64,
    description: DeferredCheckpointDescription,
}

impl MaintenancePlan {
    fn writer_label(&self) -> Option<[u8; 32]> {
        match self.proof {
            PlanProof::WriterHome(digest) => Some(digest),
            _ => None,
        }
    }

    fn ip_catchup(&self) -> bool {
        self.description.base == self.description.dp
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let plan = &self.description;
        if self
            .writer_label()
            .is_some_and(|digest| digest == [0; 32] || !plan.base.incremental || !plan.updates_ip())
            || (matches!(self.proof, PlanProof::FixedPaged | PlanProof::OrdinaryHome)
                && !self.ip_catchup())
            || self.operation.is_nil()
            || self.namespace.is_nil()
            || self.scan.is_nil()
            || self.file_count == 0
            || plan.dp.incremental
            || (plan.updates_ip() == plan.incremental_proof.is_some())
            || (!plan.updates_ip() && (!plan.base.incremental || self.ip_catchup()))
            || plan.base.volume_uuid != plan.dp.volume_uuid
            || plan.base.location.partition != plan.dp.location.partition
            || (!self.ip_catchup()
                && (plan.base.location.start_block >= plan.body_end
                    || plan.base.generation.checked_add(1) != Some(plan.dp.generation)))
            || plan.body_end.checked_add(1) != Some(plan.dp.location.start_block)
            || plan.dp.sha256 == [0; 32]
            || plan.source_proof == [0; 32]
            || plan.after_view == [0; 32]
            || plan.update_time.len() != 30
        {
            return Err(CatalogError::Invalid("周期 Full 检查点原计划无效"));
        }
        crate::ltfs::index::MetadataChange {
            modify_time: Some(plan.update_time.clone()),
            ..Default::default()
        }
        .validate()
        .map_err(|_| CatalogError::Invalid("周期 Full 检查点时间无效"))?;
        let mut payload = vec![match self.proof {
            PlanProof::WriterHome(_) => WRITER_HOME,
            PlanProof::FixedPaged => FIXED_PAGED_IP,
            PlanProof::OrdinaryHome => ORDINARY_HOME_IP,
            PlanProof::Standard if !plan.updates_ip() => 4,
            PlanProof::Standard if self.ip_catchup() => 3,
            PlanProof::Standard if plan.base.incremental => 1,
            PlanProof::Standard => 2,
        }];
        payload.extend_from_slice(self.operation.as_bytes());
        payload.extend_from_slice(self.namespace.as_bytes());
        payload.extend_from_slice(self.scan.as_bytes());
        payload.extend_from_slice(&self.file_count.to_be_bytes());
        active_volume::encode_index(&mut payload, plan.base.into());
        active_volume::encode_index(&mut payload, plan.dp.into());
        payload.extend_from_slice(&plan.ip_sha256);
        payload.extend_from_slice(&plan.body_end.to_be_bytes());
        payload.extend_from_slice(plan.update_time.as_bytes());
        payload.extend_from_slice(&plan.source_proof);
        payload.extend_from_slice(&plan.after_view);
        if let Some(proof) = &plan.incremental_proof {
            if proof.retained_ip.volume_uuid != plan.dp.volume_uuid
                || proof.retained_ip.incremental
                || proof.retained_ip.generation == 0
                || proof.retained_ip.generation > plan.base.generation
                || proof.retained_ip.location.start_block == 0
                || proof.retained_ip.sha256 == [0; 32]
                || !matches!(proof.retained_ip.location.partition, 'a' | 'b')
                || proof.retained_ip.location.partition == plan.dp.location.partition
                || proof.materialized_sha256 == [0; 32]
                || proof.ip_update_time.len() != 30
                || chrono::DateTime::parse_from_rfc3339(&proof.ip_update_time).is_err()
            {
                return Err(CatalogError::Invalid("周期 DP Full 保留 IP 证明无效"));
            }
            active_volume::encode_index(&mut payload, proof.retained_ip.into());
            payload.extend_from_slice(&proof.materialized_sha256);
            payload.extend_from_slice(proof.ip_update_time.as_bytes());
        }
        if let Some(label) = self.writer_label() {
            payload.extend_from_slice(&label);
        }
        let mut raw = Sha256::new()
            .chain_update(b"tape-rs/deferred-ip-maintenance/1")
            .chain_update(plan.base.volume_uuid.as_bytes())
            .chain_update(&payload)
            .finalize()
            .to_vec();
        raw.extend_from_slice(&payload);
        Ok(raw)
    }

    fn decode(volume: Uuid, raw: &[u8]) -> Result<Self> {
        let corrupt = || CatalogError::Corrupt("周期 Full 检查点原计划损坏");
        if !matches!(
            (raw.len(), raw.get(32).copied()),
            (323, Some(1..=3 | FIXED_PAGED_IP | ORDINARY_HOME_IP))
                | (435, Some(4))
                | (355, Some(WRITER_HOME))
        ) {
            return Err(corrupt());
        }
        let plan = Self {
            proof: match raw[32] {
                WRITER_HOME => {
                    PlanProof::WriterHome(raw[323..355].try_into().expect("fixed label digest"))
                }
                FIXED_PAGED_IP => PlanProof::FixedPaged,
                ORDINARY_HOME_IP => PlanProof::OrdinaryHome,
                _ => PlanProof::Standard,
            },
            operation: uuid_from(&raw[33..49])?,
            namespace: uuid_from(&raw[49..65])?,
            scan: uuid_from(&raw[65..81])?,
            file_count: read_u64(&raw[81..89]),
            description: DeferredCheckpointDescription {
                base: committed(active_volume::decode_index(volume, &raw[89..139])?),
                dp: committed(active_volume::decode_index(volume, &raw[139..189])?),
                ip_sha256: raw[189..221].try_into().expect("fixed IP digest"),
                incremental_proof: if raw[32] == 4 {
                    Some(DeferredIncrementalProof {
                        retained_ip: committed(active_volume::decode_index(
                            volume,
                            &raw[323..373],
                        )?),
                        materialized_sha256: raw[373..405].try_into().expect("fixed view digest"),
                        ip_update_time: std::str::from_utf8(&raw[405..435])
                            .map_err(|_| corrupt())?
                            .to_owned(),
                    })
                } else {
                    None
                },
                body_end: read_u64(&raw[221..229]),
                update_time: std::str::from_utf8(&raw[229..259])
                    .map_err(|_| corrupt())?
                    .to_owned(),
                source_proof: raw[259..291].try_into().expect("fixed source digest"),
                after_view: raw[291..323].try_into().expect("fixed view digest"),
            },
        };
        if plan.encode()? != raw {
            return Err(corrupt());
        }
        Ok(plan)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrictOrigin {
    Shared,
    Mixed,
    PagedShared,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OrdinarySource {
    history: active_volume::DeferredCheckpointHistory,
    plan: Vec<u8>,
}

struct MaintenanceOrigin {
    body: Option<Box<OrdinarySource>>,
    namespace: Uuid,
    scan: Uuid,
    file_count: u64,
    plan_sha: [u8; 32],
    fixed_paged: bool,
    origin: Option<StrictOrigin>,
}

async fn original_body_at(
    tr: &Transaction,
    base: ActiveIndexIdentity,
) -> Result<(MaintenanceOrigin, DeferredIncrementalProof)> {
    let history = active_volume::deferred_checkpoint_history_at(tr, base)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let raw = read_optional_history_plan_at(tr, &history).await?;
    let Some(raw) = raw else {
        let (plan, origin) = match Box::pin(
            super::super::super::shared_records::mixed_history_description_at(tr, &history),
        )
        .await?
        {
            Some(plan) => Some((plan, StrictOrigin::Mixed)),
            None => Box::pin(
                super::super::super::shared_records::shared_history_description_at(tr, &history),
            )
            .await?
            .map(|plan| (plan, StrictOrigin::Shared)),
        }
        .ok_or(CatalogError::Incomplete)?;
        let proof = plan.incremental_proof.ok_or(CatalogError::Incomplete)?;
        if history.ip_sha != [0; 32] || plan.dp.incremental {
            return Err(CatalogError::Corrupt("共享 DP Full 原 IP 欠账不同"));
        }
        return Ok((
            MaintenanceOrigin {
                body: None,
                namespace: history.namespace,
                scan: history.scan,
                file_count: history.file_count,
                plan_sha: history.plan_sha,
                fixed_paged: false,
                origin: Some(origin),
            },
            proof,
        ));
    };
    // Keep the original plan here. Member reconstruction belongs only to
    // physical maintenance, never the settled-history checks on GET/PUT.
    let typed = typed_checkpoint::is_typed_plan(&raw);
    let paged_shared = if typed {
        Box::pin(typed_checkpoint::require_optional_history_at(
            tr, &raw, &history,
        ))
        .await?
    } else {
        false
    };
    if !matches!(
        raw[32],
        3 | 4
            | 6
            | 7
            | typed_checkpoint::DP_ONLY_VERSION
            | typed_checkpoint::COMMON_DP_ONLY_VERSION
    ) || history.ip_sha != [0; 32]
    {
        return Err(CatalogError::Corrupt("周期 IP 欠账缺少原增量检查点证明"));
    }
    let proof = DeferredIncrementalProof {
        retained_ip: committed(active_volume::decode_index(
            base.volume_uuid,
            &raw[267..317],
        )?),
        materialized_sha256: raw[317..349].try_into().expect("fixed materialized digest"),
        ip_update_time: std::str::from_utf8(&raw[349..379])
            .map_err(|_| CatalogError::Corrupt("原 IP 时间损坏"))?
            .to_owned(),
    };
    Ok((
        MaintenanceOrigin {
            namespace: history.namespace,
            scan: history.scan,
            file_count: history.file_count,
            plan_sha: history.plan_sha,
            fixed_paged: typed && !paged_shared,
            origin: paged_shared.then_some(StrictOrigin::PagedShared),
            body: (!typed).then(|| Box::new(OrdinarySource { history, plan: raw })),
        },
        proof,
    ))
}

// A DP-only idle Full is backed by its immediate settled incremental body
// checkpoint, independently of the previously retained IP generation.
async fn original_at(
    tr: &Transaction,
    base: ActiveIndexIdentity,
) -> Result<(MaintenanceOrigin, DeferredIncrementalProof)> {
    if !base.incremental
        && let Some(raw) = tr
            .get(
                &active_volume::deferred_maintenance_history_key(base),
                false,
            )
            .await?
    {
        let plan = MaintenancePlan::decode(base.volume_uuid, &raw)?;
        if !plan.description.updates_ip() {
            let (mut history, original) =
                original_body_at(tr, plan.description.base.into()).await?;
            validate_maintenance_origin(tr, base, &plan, &history, &original).await?;
            history.plan_sha = Sha256::digest(&raw).into();
            return Ok((
                history,
                plan.description
                    .incremental_proof
                    .ok_or(CatalogError::Incomplete)?,
            ));
        }
    }
    original_body_at(tr, base).await
}

async fn validate_maintenance_origin(
    tr: &Transaction,
    index: ActiveIndexIdentity,
    plan: &MaintenancePlan,
    original: &MaintenanceOrigin,
    proof: &DeferredIncrementalProof,
) -> Result<()> {
    if plan.ip_catchup()
        || ActiveIndexIdentity::from(plan.description.dp) != index
        || plan.namespace != original.namespace
        || plan.scan != original.scan
        || plan.file_count != original.file_count
        || plan.description.source_proof != original.plan_sha
        || plan.description.after_view != proof.materialized_sha256
        || plan
            .description
            .incremental_proof
            .as_ref()
            .is_some_and(|retained| {
                retained.retained_ip != proof.retained_ip
                    || retained.ip_update_time != proof.ip_update_time
            })
        || active_volume::stored_file_count_at(tr, index).await? != Some(plan.file_count)
    {
        return Err(CatalogError::Corrupt(
            "周期 Full 历史未绑定原增量和维护计划",
        ));
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn require_deferred_maintenance_history_at(
    tr: &Transaction,
    index: ActiveIndexIdentity,
    operation: Uuid,
) -> Result<()> {
    let raw = tr
        .get(
            &active_volume::deferred_maintenance_history_key(index),
            false,
        )
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let plan = MaintenancePlan::decode(index.volume_uuid, &raw)?;
    let (original, proof) = original_body_at(tr, plan.description.base.into()).await?;
    if plan.operation != operation {
        return Err(CatalogError::Corrupt("周期 Full 历史操作不同"));
    }
    validate_maintenance_origin(tr, index, &plan, &original, &proof).await
}

pub(in crate::managed_catalog) async fn deferred_maintenance_retains_ip_at(
    tr: &Transaction,
    index: ActiveIndexIdentity,
) -> Result<bool> {
    let raw = tr
        .get(
            &active_volume::deferred_maintenance_history_key(index),
            false,
        )
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let plan = MaintenancePlan::decode(index.volume_uuid, &raw)?;
    if ActiveIndexIdentity::from(plan.description.dp) != index || plan.ip_catchup() {
        return Err(CatalogError::Corrupt("周期 DP Full 欠账缺少原维护计划"));
    }
    let (history, proof) = original_body_at(tr, plan.description.base.into()).await?;
    validate_maintenance_origin(tr, index, &plan, &history, &proof).await?;
    Ok(!plan.description.updates_ip())
}

async fn verified_ip_catchup_at(
    tr: &Transaction,
    index: ActiveIndexIdentity,
) -> Result<MaintenancePlan> {
    let copy = tr
        .get(
            &active_volume::deferred_ip_catchup_history_key(index),
            false,
        )
        .await?;
    let in_copy_history = copy.is_some();
    let raw = match copy {
        Some(raw) => raw,
        None => tr
            .get(
                &active_volume::deferred_maintenance_history_key(index),
                false,
            )
            .await?
            .ok_or(CatalogError::Incomplete)?,
    };
    let plan = MaintenancePlan::decode(index.volume_uuid, &raw)?;
    let (original, proof) = original_at(tr, index).await?;
    if !plan.ip_catchup()
        || (plan.proof == PlanProof::FixedPaged && !original.fixed_paged)
        || (plan.proof == PlanProof::OrdinaryHome
            && !original
                .body
                .as_ref()
                .is_some_and(|body| body.history.index.incremental == in_copy_history))
        || ActiveIndexIdentity::from(plan.description.dp) != index
        || plan.namespace != original.namespace
        || plan.scan != original.scan
        || plan.file_count != original.file_count
        || plan.description.source_proof != original.plan_sha
        || plan.description.after_view != proof.materialized_sha256
        || active_volume::stored_file_count_at(tr, index).await? != Some(plan.file_count)
    {
        return Err(CatalogError::Corrupt("IP 追平历史未绑定原 DP Full"));
    }
    Ok(plan)
}

pub(in crate::managed_catalog) async fn require_deferred_ip_catchup_at(
    tr: &Transaction,
    index: ActiveIndexIdentity,
) -> Result<()> {
    verified_ip_catchup_at(tr, index).await.map(|_| ())
}

pub(in crate::managed_catalog) async fn shared_ip_catchup_description_at(
    tr: &Transaction,
    index: ActiveIndexIdentity,
) -> Result<DeferredCheckpointDescription> {
    let plan = verified_ip_catchup_at(tr, index).await?;
    let (origin, _) = original_at(tr, index).await?;
    if origin.origin != Some(StrictOrigin::Shared) {
        return Err(CatalogError::Corrupt("共享 IP 追平缺少原共享计划"));
    }
    Ok(plan.description)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Context {
    body: Option<Box<OrdinarySource>>,
    namespace: Uuid,
    scan: Uuid,
    base: ActiveIndexIdentity,
    file_count: u64,
    source_proof: [u8; 32],
    original: DeferredIncrementalProof,
    stored: Option<MaintenancePlan>,
    fixed_paged: bool,
    origin: Option<StrictOrigin>,
}

/// Inventory fencing can postpone work. It cannot turn a recorded debt
/// into a clean volume for the caller of a mandatory checkpoint.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ScopeRequirement {
    Probe,
    Required,
}

async fn context_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    epoch: u64,
    volume: Uuid,
    reservation: ReservationKey,
) -> Result<Option<Context>> {
    scoped_context_at(
        tr,
        serial,
        route,
        epoch,
        volume,
        reservation,
        ScopeRequirement::Required,
    )
    .await
}

async fn scoped_context_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    epoch: u64,
    volume: Uuid,
    reservation: ReservationKey,
    scope: ScopeRequirement,
) -> Result<Option<Context>> {
    let namespace = volume_write_binding::require_deferred_checkpoint_writer_at(
        tr,
        serial,
        route,
        epoch,
        volume,
        reservation,
    )
    .await?;
    maintenance_for_writer_at(tr, serial, namespace, epoch, volume, scope).await
}

async fn maintenance_for_writer_at(
    tr: &Transaction,
    serial: &str,
    namespace: Uuid,
    epoch: u64,
    volume: Uuid,
    scope: ScopeRequirement,
) -> Result<Option<Context>> {
    let pending = tr
        .get(&active_volume::deferred_maintenance_key(volume), false)
        .await?;
    let Some(base) = active_volume::deferred_ip_debt_at(tr, volume).await? else {
        if pending.is_some() {
            return Err(CatalogError::Corrupt("周期 Full 计划缺少原 IP 欠账"));
        }
        return Ok(None);
    };
    control::management::handoff::drive::require_unsealed(tr, namespace, serial).await?;
    if !control::management::handoff::drive::release_checkpoint_scoped_at(
        tr, namespace, serial, volume,
    )
    .await?
    {
        return match scope {
            ScopeRequirement::Probe => Ok(None),
            ScopeRequirement::Required => Err(CatalogError::PoolBusy),
        };
    }
    let (scan, observed) = active_volume::observed_at(tr, serial, volume).await?;
    let (history, original) = original_at(tr, base).await?;
    if !base.incremental
        && let Some(body) = &history.body
    {
        // A direct Full owns m only after catch-up. An idle Full already
        // has its authenticated v4 in m. Neither may have a completed mi.
        if tr
            .get(&active_volume::deferred_ip_catchup_history_key(base), false)
            .await?
            .is_some()
            || (!body.history.index.incremental
                && tr
                    .get(
                        &active_volume::deferred_maintenance_history_key(base),
                        false,
                    )
                    .await?
                    .is_some())
        {
            return Err(CatalogError::Corrupt("普通 IP 原欠账与已结清历史冲突"));
        }
    }
    if history.origin == Some(StrictOrigin::Mixed) {
        for key in [
            active_volume::deferred_maintenance_history_key(base),
            active_volume::deferred_ip_catchup_history_key(base),
        ] {
            if tr.get(&key, false).await?.is_some() {
                return Err(CatalogError::Corrupt("混合 IP 原欠账与已结清历史冲突"));
            }
        }
    }
    if history.origin.is_some() {
        volume_write_binding::require_execution_at(tr, namespace, volume, epoch).await?;
    }

    let stored = pending
        .as_ref()
        .map(|raw| MaintenancePlan::decode(volume, raw))
        .transpose()?;
    if observed != base
        || history.namespace != namespace
        || history.scan != scan.id
        || active_volume::file_count_at(tr, serial, volume).await? != history.file_count
    {
        return Err(CatalogError::Corrupt("周期 Full 欠账与当前卷不同"));
    }
    if stored.as_ref().is_some_and(|plan| {
        (plan.proof == PlanProof::FixedPaged && !history.fixed_paged)
            || (plan.proof == PlanProof::OrdinaryHome && history.body.is_none())
            || plan.namespace != namespace
            || plan.scan != scan.id
            || plan.file_count != history.file_count
            || ActiveIndexIdentity::from(plan.description.base) != base
            || plan.description.source_proof != history.plan_sha
            || plan.description.after_view != original.materialized_sha256
            || plan
                .description
                .incremental_proof
                .as_ref()
                .is_some_and(|proof| {
                    proof.retained_ip != original.retained_ip
                        || proof.ip_update_time != original.ip_update_time
                })
    }) {
        return Err(CatalogError::Corrupt("周期 Full 封存计划与原欠账不同"));
    }
    Ok(Some(Context {
        body: history.body,
        namespace,
        scan: scan.id,
        base,
        file_count: history.file_count,
        source_proof: history.plan_sha,
        original,
        stored,
        fixed_paged: history.fixed_paged,
        origin: history.origin,
    }))
}

// Only physical maintenance needs this extra check. Classifying work and
// probing due times must not acquire execution rights. Strict sources
// already check isolation when loading their context in this transaction.
async fn require_maintenance_write_at(
    tr: &Transaction,
    context: &Context,
    epoch: u64,
) -> Result<()> {
    require_quiet(tr, context).await?;
    if context.origin.is_none() {
        volume_write_binding::require_execution_at(
            tr,
            context.namespace,
            context.base.volume_uuid,
            epoch,
        )
        .await?;
    }
    Ok(())
}

async fn require_quiet(tr: &Transaction, context: &Context) -> Result<()> {
    let volume = context.base.volume_uuid;
    control::node_attempts::require_no_node_pending_at(tr, volume).await?;
    if active_volume::ordinary_recovery_active(tr, volume).await? {
        return Err(CatalogError::PoolBusy);
    }
    let next = context
        .base
        .generation
        .checked_add(1)
        .ok_or(CatalogError::Invalid("卷代次溢出"))?;
    for generation in [context.base.generation, next] {
        if !super::super::super::super::volume_reservations_empty(tr, volume, generation).await?
            || tr
                .get(&active_batch::batch_key(volume, generation), false)
                .await?
                .is_some()
            || tr
                .get(&active_batch::prepared_batch_key(volume, generation), false)
                .await?
                .is_some()
        {
            return Err(CatalogError::PoolBusy);
        }
    }
    // The original admission's volume range must be empty as well.
    let prefix = super::super::super::volume_prefix_for(context.namespace, volume);
    if !read_page(tr, &prefix, None, 1, false)
        .await?
        .items
        .is_empty()
    {
        return Err(CatalogError::PoolBusy);
    }
    super::super::super::require_no_live_frontier_at(tr, context.namespace, volume).await
}

// Walk only the bounded, immutable deferred predecessor chain. For a
// legacy baseline without a recorded Full time, the retained IP timestamp
// is an early candidate and the physical mount independently checks DP age.
async fn last_full_time_at(
    tr: &Transaction,
    mut index: ActiveIndexIdentity,
) -> Result<Option<String>> {
    for _ in 0..=5 {
        if let Some(history) = active_volume::deferred_checkpoint_history_at(tr, index).await? {
            let Some(raw) = read_optional_history_plan_at(tr, &history).await? else {
                let plan = match Box::pin(
                    super::super::super::shared_records::mixed_history_description_at(tr, &history),
                )
                .await?
                {
                    Some(plan) => Some(plan),
                    None => {
                        Box::pin(
                            super::super::super::shared_records::shared_history_description_at(
                                tr, &history,
                            ),
                        )
                        .await?
                    }
                }
                .ok_or(CatalogError::Incomplete)?;
                if !index.incremental {
                    return Ok(Some(plan.update_time));
                }
                index = plan.base.into();
                continue;
            };
            if !index.incremental {
                return Ok(Some(
                    std::str::from_utf8(&raw[205..235])
                        .map_err(|_| CatalogError::Corrupt("DP Full 时间损坏"))?
                        .to_owned(),
                ));
            }
            index = active_volume::decode_index(index.volume_uuid, &raw[65..115])?;
        } else if !index.incremental {
            let Some(raw) = tr
                .get(
                    &active_volume::deferred_maintenance_history_key(index),
                    false,
                )
                .await?
            else {
                return Ok(None);
            };
            let plan = MaintenancePlan::decode(index.volume_uuid, &raw)?;
            if plan.description.dp != committed(index) || plan.ip_catchup() {
                return Err(CatalogError::Corrupt("DP Full 历史不同"));
            }
            return Ok(Some(plan.description.update_time));
        } else {
            return Ok(None);
        }
    }
    Err(CatalogError::Corrupt("DP 增量链超出边界"))
}

// A normal DP-only checkpoint may opt into the same strict dispatcher
// without a shared-record qualification. Only the exact current writer's
// settled tail can authorize retention of the fresh physical mount.
async fn ordinary_ip_retained_eod_at(
    tr: &Transaction,
    context: &Context,
    epoch: u64,
    check_original_layout: bool,
) -> Result<Option<u64>> {
    let Some(raw) = tr
        .get(
            &volume_write_binding::append_tail_key(context.namespace, context.base.volume_uuid),
            false,
        )
        .await?
    else {
        return Ok(None);
    };
    let eod = if check_original_layout {
        let Some(eod) = volume_write_binding::current_append_eod(&raw, epoch, context.base)? else {
            return Ok(None);
        };
        eod
    } else {
        let Some(end) = raw.len().checked_sub(8) else {
            return Ok(None);
        };
        let eod = read_u64(&raw[end..]);
        if !volume_write_binding::append_tail(epoch, context.base, eod)
            .is_ok_and(|expected| raw.as_ref() == expected.as_slice())
        {
            return Ok(None);
        }
        eod
    };
    Ok(Some(eod))
}

// A missing or stale tail changes read order, never the layout that
// the original durable body members have proven for this generation.
#[derive(Clone, Copy, PartialEq, Eq)]
struct BodyLayout {
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: ReservationKey,
    block_size: u32,
    current_eod: Option<u64>,
}

impl BodyLayout {
    fn original_writer(
        self,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
    ) -> bool {
        self.route == route && self.epoch == epoch && self.reservation == reservation
    }

    fn dp_first_eod(self) -> Option<u64> {
        self.current_eod
            .filter(|_| self.block_size as usize == crate::tape::commands::BATCH_RECORD_BYTES)
    }
}

async fn body_layout_at(
    tr: &Transaction,
    serial: &str,
    context: &Context,
    epoch: u64,
) -> Result<BodyLayout> {
    let current_eod = ordinary_ip_retained_eod_at(tr, context, epoch, true).await?;
    let original = context.body.as_ref().ok_or(CatalogError::Incomplete)?;
    let members = Box::pin(super::super::original_checkpoint_members(
        tr,
        &original.history,
        &original.plan,
    ))
    .await?;
    let first = &members.first().ok_or(CatalogError::Incomplete)?.0.admission;
    if first.block_size == 0
        || members.iter().any(|(member, _)| {
            let admission = &member.admission;
            let intent = &admission.original;
            admission.block_size != first.block_size
                || (!context.base.incremental
                    && (admission.route != first.route
                        || admission.reservation != first.reservation
                        || intent.owner_epoch != first.original.owner_epoch
                        || intent.namespace != context.namespace
                        || intent.volume_id != context.base.volume_uuid
                        || intent.volume_scan_id != context.scan
                        || intent.library_serial != serial))
        })
    {
        return Err(CatalogError::Corrupt("原检查点成员布局或写驱身份不同"));
    }
    Ok(BodyLayout {
        block_size: first.block_size,
        route: first.route,
        epoch: first.original.owner_epoch,
        reservation: first.reservation,
        current_eod,
    })
}

#[derive(Clone, Copy)]
struct RetainedIpCatchupScope<'a, 'device> {
    origin: Option<StrictOrigin>,
    transport: &'a super::super::super::shared_records::SharedCheckpointTransport<'device>,
    base: ActiveIndexIdentity,
    plan_sha: [u8; 32],
    dp_eod: u64,
}

#[derive(Clone, Copy)]
struct MaintenanceRequest<'a> {
    copy_layout: Option<BodyLayout>,
    fresh_incremental: bool,
    serial: &'a str,
    route: ActiveLibraryRoute,
    epoch: u64,
    volume_id: Uuid,
    reservation: ReservationKey,
    context: &'a Context,
}

impl MaintenanceRequest<'_> {
    // Only live ordinary A2 attempts pay for the retired group. Check the
    // same immutable source again at each FDB boundary before proceeding.
    async fn recheck_copy_at(
        self,
        tr: &Transaction,
        fresh: &Context,
        scope: Option<RetainedIpCatchupScope<'_, '_>>,
        eod: u64,
    ) -> Result<()> {
        if let Some(layout) = self.copy_layout {
            if fresh.body != self.context.body
                || Box::pin(body_layout_at(tr, self.serial, fresh, self.epoch)).await? != layout
                || layout.current_eod.is_some_and(|tail| tail != eod)
            {
                return Err(CatalogError::Incomplete);
            }
            // Even a prior writer's same-generation tail must agree with
            // the independent mount. Missing evidence never grants DP-first.
            if layout.current_eod.is_none() {
                volume_write_binding::require_review_tail_at(tr, fresh.namespace, fresh.base, eod)
                    .await?;
            }
        } else if let Some(scope) = scope.filter(|s| s.origin.is_none())
            && ordinary_ip_retained_eod_at(tr, fresh, self.epoch, false).await?
                != Some(scope.dp_eod)
        {
            return Err(CatalogError::Incomplete);
        }
        Ok(())
    }
}

enum MaintenancePurpose {
    Idle,
    Forced,
    OrdinaryHome(Option<Box<crate::ltfs::volume::VolumeSession>>),
    // A forced operation first had to recover an older DP-only plan.
    CatchUp(ActiveIndexIdentity),
}

/// In-memory result of one settlement. Never reconstructed from FDB.
pub(crate) struct MaintenanceCompletion {
    pub(crate) index: ActiveIndexIdentity,
    dp_only: bool,
    pub(crate) unload_end: Option<crate::ltfs::volume::VerifiedUnloadEnd>,
}

impl MaintenanceCompletion {
    fn index_only(index: ActiveIndexIdentity) -> Self {
        Self {
            index,
            dp_only: false,
            unload_end: None,
        }
    }
}

impl ManagedCatalog {
    /// An ordinary loaded-drive restart may preserve settled DP Full debt.
    /// A previously sealed maintenance operation still follows its recovery path.
    pub(crate) async fn recover_clean_deferred_dp_full<'a>(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume_id: Uuid,
        reservation: ReservationKey,
        device: &'a dyn crate::scsi::transport::ScsiTransport,
    ) -> crate::error::Result<Option<LtfsVolume<'a>>> {
        #[cfg(not(test))]
        if device.execution_guard().is_none() {
            return Err(crate::error::TapeError::Refused {
                reason: "DP Full 恢复需要逐命令执行许可".into(),
            });
        }
        let catalog = |error: CatalogError| crate::error::TapeError::Catalog(error.to_string());
        let context = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            let Some(context) = context_at(&tr, serial, route, epoch, volume_id, reservation)
                .await
                .map_err(catalog)?
            else {
                return Ok(None);
            };
            if context.origin.is_some() {
                return Ok(None);
            }
            if context.stored.is_some() || context.base.incremental {
                return Ok(None);
            }
            require_quiet(&tr, &context).await.map_err(catalog)?;
            context
        };
        let mut volume = LtfsVolume::mount_for_deferred_recovery(device, reservation)?;
        let lane = device.guarded_handle_id();
        let _lane = lane
            .map(|id| device.pin_guarded_lane(Some(id)))
            .transpose()?;
        let guard = device.execution_guard();
        let medium = device.medium_change_token();
        volume.verify_clean_deferred_dp_full(
            committed(context.base),
            &context.original,
            context.source_proof,
        )?;
        let verified_epoch = device.session_epoch();
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(catalog)?;
        let fresh = context_at(&tr, serial, route, epoch, volume_id, reservation)
            .await
            .map_err(catalog)?;
        if fresh.as_ref() != Some(&context) {
            return Err(catalog(CatalogError::Incomplete));
        }
        require_quiet(&tr, &context).await.map_err(catalog)?;
        volume_write_binding::require_review_tail_at(
            &tr,
            context.namespace,
            context.base,
            volume.append_position(),
        )
        .await
        .map_err(catalog)?;
        crate::scsi::reservation::verify_holder_without_ua_retry(device, reservation)?;
        if verified_epoch.is_none()
            || verified_epoch != device.session_epoch()
            || lane != device.guarded_handle_id()
            || guard != device.execution_guard()
            || medium != device.medium_change_token()
        {
            return Err(crate::error::TapeError::ReadIntegrity(
                "DP Full 恢复期间设备状态改变",
            ));
        }
        Ok(Some(volume))
    }

    /// Recovery may run before the changer has sealed inventory. It must
    /// restore its own writer without starting out-of-scope maintenance.
    pub(crate) async fn writer_ip_recovery_ready(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume: Uuid,
        reservation: ReservationKey,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        Ok(scoped_context_at(
            &tr,
            serial,
            route,
            epoch,
            volume,
            reservation,
            ScopeRequirement::Probe,
        )
        .await?
        .is_some())
    }

    /// Classify under the original writer, before any device access. The
    /// body includes pending recovery and must run its own admission checks.
    pub(crate) async fn writer_return_plan(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume: Uuid,
        reservation: ReservationKey,
    ) -> Result<WriterReturnPlan> {
        let tr = self.db.create_trx()?;
        let ns = volume_write_binding::require_deferred_checkpoint_writer_at(
            &tr,
            serial,
            route,
            epoch,
            volume,
            reservation,
        )
        .await?;
        self.checkpoint_turn_at(&tr, serial, route, volume, epoch, false)
            .await?;
        let body = Self::pending_writer_body_at(&tr, serial, route, epoch, volume, ns).await?;
        if !matches!(body, PendingWriterBody::Ordinary) {
            if tr
                .get(&active_volume::deferred_maintenance_key(volume), false)
                .await?
                .is_some()
            {
                return Err(CatalogError::PoolBusy);
            }
            return Ok(WriterReturnPlan::Body(Box::new(body)));
        }
        let Some(context) =
            maintenance_for_writer_at(&tr, serial, ns, epoch, volume, ScopeRequirement::Required)
                .await?
        else {
            let (_, verified) =
                crate::managed_catalog::unload::verified_boundary_at(&tr, serial, volume).await?;
            return Ok(if verified {
                WriterReturnPlan::Settled
            } else {
                WriterReturnPlan::VerifyMedia
            });
        };
        require_quiet(&tr, &context).await?;
        Ok(if context.stored.is_some() {
            WriterReturnPlan::ResumeMaintenance
        } else if context.base.incremental {
            WriterReturnPlan::FinishIncremental
        } else {
            WriterReturnPlan::IpOnly
        })
    }

    pub(crate) async fn deferred_ip_maintenance_due(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume: Uuid,
        reservation: ReservationKey,
        force: bool,
    ) -> Result<bool> {
        self.deferred_ip_maintenance_due_policy(
            serial,
            route,
            epoch,
            volume,
            reservation,
            force,
            true,
        )
        .await
    }

    pub(crate) async fn deferred_ip_maintenance_due_policy(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume: Uuid,
        reservation: ReservationKey,
        force: bool,
        routine_ip: bool,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        let scope = if force {
            ScopeRequirement::Required
        } else {
            ScopeRequirement::Probe
        };
        let Some(context) =
            scoped_context_at(&tr, serial, route, epoch, volume, reservation, scope).await?
        else {
            return Ok(false);
        };
        if force || context.stored.is_some() {
            return Ok(true);
        }
        let time = if routine_ip {
            context.original.ip_update_time
        } else if context.base.incremental {
            last_full_time_at(&tr, context.base)
                .await?
                .unwrap_or(context.original.ip_update_time)
        } else {
            return Ok(false);
        };
        let time = chrono::DateTime::parse_from_rfc3339(&time)
            .map_err(|_| CatalogError::Corrupt("原 Full 时间损坏"))?;
        let age = chrono::Utc::now().signed_duration_since(time).num_seconds();
        Ok(!(0..300).contains(&age))
    }

    pub(crate) async fn checkpoint_deferred_ip_maintenance(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume_id: Uuid,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> crate::error::Result<Option<ActiveIndexIdentity>> {
        self.checkpoint_deferred_ip_maintenance_with_admission(
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            device,
            || true,
        )
        .await
    }

    pub(crate) async fn checkpoint_deferred_ip_maintenance_with_admission(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume_id: Uuid,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        admit: impl FnMut() -> bool,
    ) -> crate::error::Result<Option<ActiveIndexIdentity>> {
        self.checkpoint_ip_for_unload(
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            device,
            false,
            admit,
        )
        .await
        .map(|done| done.map(|completion| completion.index))
    }

    pub(crate) async fn checkpoint_ip_for_unload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume_id: Uuid,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        ordinary_home: bool,
        admit: impl FnMut() -> bool,
    ) -> crate::error::Result<Option<MaintenanceCompletion>> {
        self.checkpoint_ip_for_unload_in_session(
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            device,
            ordinary_home,
            None,
            admit,
        )
        .await
    }

    pub(crate) async fn checkpoint_ip_for_unload_in_session(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume_id: Uuid,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        ordinary_home: bool,
        writer: Option<Box<crate::ltfs::volume::VolumeSession>>,
        mut admit: impl FnMut() -> bool,
    ) -> crate::error::Result<Option<MaintenanceCompletion>> {
        let result = self
            .checkpoint_deferred_maintenance_inner(
                serial,
                route,
                epoch,
                volume_id,
                reservation,
                device,
                if ordinary_home {
                    MaintenancePurpose::OrdinaryHome(writer)
                } else {
                    MaintenancePurpose::Forced
                },
                &mut admit,
                chrono::Utc::now(),
                None,
                None,
            )
            .await?;
        let Some(mut completed) = result else {
            return Ok(None);
        };
        let target = completed.index;
        // Finish exactly the original plan. A recovered DP-only plan is
        // the sole reason for a second turn. Never follow a new writer.
        if completed.dp_only {
            drop(completed);
            completed = self
                .checkpoint_deferred_maintenance_inner(
                    serial,
                    route,
                    epoch,
                    volume_id,
                    reservation,
                    device,
                    MaintenancePurpose::CatchUp(target),
                    &mut || true,
                    chrono::Utc::now(),
                    None,
                    None,
                )
                .await?
                .ok_or(crate::error::TapeError::ReadIntegrity(
                    "原 DP Full 的 IP 追平未完成",
                ))?;
        }
        if completed.dp_only || completed.index != target || target.incremental {
            return Err(crate::error::TapeError::ReadIntegrity(
                "IP 追平未匹配原 DP Full",
            ));
        }
        let confirm = async {
            let tr = self.db.create_trx()?;
            let ns = volume_write_binding::require_deferred_checkpoint_writer_at(
                &tr,
                serial,
                route,
                epoch,
                volume_id,
                reservation,
            )
            .await?;
            volume_write_binding::require_deferred_release_at(&tr, ns, volume_id).await?;
            let (_, observed) = active_volume::observed_at(&tr, serial, volume_id).await?;
            if observed != target {
                return Err(CatalogError::Incomplete);
            }
            Ok(())
        };
        confirm
            .await
            .map_err(|e| crate::error::TapeError::Catalog(e.to_string()))?;
        Ok(Some(completed))
    }

    pub(crate) async fn checkpoint_deferred_maintenance_with_policy(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume_id: Uuid,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        force_ip: bool,
        admit: impl FnMut() -> bool,
    ) -> crate::error::Result<Option<ActiveIndexIdentity>> {
        self.checkpoint_deferred_maintenance_at(
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            device,
            force_ip,
            admit,
            chrono::Utc::now(),
        )
        .await
    }

    pub(crate) async fn checkpoint_deferred_maintenance_at(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume_id: Uuid,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        force_ip: bool,
        mut admit: impl FnMut() -> bool,
        now: chrono::DateTime<chrono::Utc>,
    ) -> crate::error::Result<Option<ActiveIndexIdentity>> {
        self.checkpoint_deferred_maintenance_inner(
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            device,
            if force_ip {
                MaintenancePurpose::Forced
            } else {
                MaintenancePurpose::Idle
            },
            &mut admit,
            now,
            None,
            None,
        )
        .await
        .map(|done| done.map(|completion| completion.index))
    }

    pub(in crate::managed_catalog) async fn checkpoint_proven_standalone_shared_ip_maintenance(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume_id: Uuid,
        reservation: ReservationKey,
        transport: &super::super::super::shared_records::SharedCheckpointTransport<'_>,
        base: ActiveIndexIdentity,
        plan_sha: [u8; 32],
        dp_eod: u64,
        admit: &mut dyn FnMut() -> bool,
    ) -> crate::error::Result<Option<ActiveIndexIdentity>> {
        self.checkpoint_deferred_maintenance_inner(
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            transport,
            MaintenancePurpose::Forced,
            admit,
            chrono::Utc::now(),
            Some(RetainedIpCatchupScope {
                origin: Some(StrictOrigin::Shared),
                transport,
                base,
                plan_sha,
                dp_eod,
            }),
            None,
        )
        .await
        .map(|done| done.map(|completion| completion.index))
    }

    #[cfg(test)]
    pub(in crate::managed_catalog) async fn fixture_checkpoint_shared_ip_maintenance(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume_id: Uuid,
        reservation: ReservationKey,
        transport: &super::super::super::shared_records::SharedCheckpointTransport<'_>,
        base: ActiveIndexIdentity,
        plan_sha: [u8; 32],
        dp_eod: u64,
    ) -> crate::error::Result<Option<ActiveIndexIdentity>> {
        self.checkpoint_proven_standalone_shared_ip_maintenance(
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            transport,
            base,
            plan_sha,
            dp_eod,
            &mut || true,
        )
        .await
    }

    pub(in crate::managed_catalog) async fn checkpoint_proven_mixed_ip_maintenance(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume_id: Uuid,
        reservation: ReservationKey,
        transport: &super::super::super::shared_records::SharedCheckpointTransport<'_>,
        base: ActiveIndexIdentity,
        plan_sha: [u8; 32],
        dp_eod: u64,
        admit: &mut dyn FnMut() -> bool,
    ) -> crate::error::Result<Option<ActiveIndexIdentity>> {
        self.checkpoint_deferred_maintenance_inner(
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            transport,
            MaintenancePurpose::Forced,
            admit,
            chrono::Utc::now(),
            Some(RetainedIpCatchupScope {
                origin: Some(StrictOrigin::Mixed),
                transport,
                base,
                plan_sha,
                dp_eod,
            }),
            None,
        )
        .await
        .map(|done| done.map(|completion| completion.index))
    }

    async fn checkpoint_deferred_maintenance_inner<'a>(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume_id: Uuid,
        reservation: ReservationKey,
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        purpose: MaintenancePurpose,
        admit: &mut dyn FnMut() -> bool,
        now: chrono::DateTime<chrono::Utc>,
        strict_scope: Option<RetainedIpCatchupScope<'_, '_>>,
        verified_mount: Option<LtfsVolume<'a>>,
    ) -> crate::error::Result<Option<MaintenanceCompletion>> {
        let force_ip = !matches!(purpose, MaintenancePurpose::Idle);
        let ordinary_home = matches!(purpose, MaintenancePurpose::OrdinaryHome(_));
        let idle_sg = !force_ip && device.has_sg_session_epoch();
        let execution = device.execution_guard();
        #[cfg(not(test))]
        if execution.is_none() {
            return Err(crate::error::TapeError::Refused {
                reason: "周期 Full 检查点需要逐命令执行许可".into(),
            });
        }
        let catalog = |error: CatalogError| crate::error::TapeError::Catalog(error.to_string());
        let (context, body_layout) = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            let scope = if force_ip || strict_scope.is_some() {
                ScopeRequirement::Required
            } else {
                ScopeRequirement::Probe
            };
            let Some(context) =
                scoped_context_at(&tr, serial, route, epoch, volume_id, reservation, scope)
                    .await
                    .map_err(catalog)?
            else {
                return Ok(None);
            };
            if let MaintenancePurpose::CatchUp(target) = purpose
                && (target.incremental || context.base != target || context.stored.is_some())
            {
                return Err(catalog(CatalogError::Incomplete));
            }
            require_maintenance_write_at(&tr, &context, epoch)
                .await
                .map_err(catalog)?;
            // An idle SG promotion can read both original partitions in the
            // same order as a fresh return, without borrowing its writer.
            let fresh_incremental = (ordinary_home || idle_sg)
                && context.stored.is_none()
                && context.origin.is_none()
                && context.base.incremental
                && strict_scope.is_none()
                && verified_mount.is_none();
            let ordinary_copy = !context.base.incremental
                && context.body.is_some()
                && verified_mount.is_none()
                && context
                    .stored
                    .as_ref()
                    .map_or(ordinary_home, |plan| plan.proof == PlanProof::OrdinaryHome);
            let layout = if fresh_incremental || ordinary_copy {
                Some(
                    Box::pin(body_layout_at(&tr, serial, &context, epoch))
                        .await
                        .map_err(catalog)?,
                )
            } else {
                None
            };
            (context, layout)
        };
        let fresh_incremental = context.base.incremental && body_layout.is_some();
        let copy_layout = body_layout.filter(|_| !fresh_incremental);
        // A foreground admission callback can coincide with losing the
        // original execution grant. Do not requalify a replacement grant
        // for the capability probes or the independent recovery mount.
        let check_copy_grant = || {
            if copy_layout.is_some()
                && (execution.is_none() || device.execution_guard() != execution)
            {
                return Err(crate::error::TapeError::ReadIntegrity(
                    "普通 IP 追平原执行许可改变",
                ));
            }
            Ok(())
        };
        let original_eod = copy_layout
            .filter(|layout| layout.original_writer(route, epoch, reservation))
            .and_then(BodyLayout::dp_first_eod);
        if strict_scope.is_none() && context.origin == Some(StrictOrigin::Mixed) {
            if !force_ip && context.stored.is_none() {
                return Ok(None);
            }
            return Box::pin(self.checkpoint_original_mixed_shared_ip_debt(
                context.namespace,
                volume_id,
                route,
                epoch,
                reservation,
                device,
                admit,
            ))
            .await
            .map(|done| done.map(MaintenanceCompletion::index_only));
        }
        if strict_scope.is_none() && context.origin == Some(StrictOrigin::Shared) {
            // A sealed original IP operation can also resume during idle.
            // No new periodic DP Full is due for a shared DP Full.
            if !force_ip && context.stored.is_none() {
                return Ok(None);
            }
            return Box::pin(self.checkpoint_original_standalone_shared_ip_debt(
                context.namespace,
                volume_id,
                route,
                epoch,
                reservation,
                device,
                admit,
            ))
            .await
            .map(|done| done.map(MaintenanceCompletion::index_only));
        }
        if strict_scope.is_none() && context.origin == Some(StrictOrigin::PagedShared) {
            if context.stored.is_none() && (!force_ip || !admit()) {
                return Ok(None);
            }
            let transport =
                super::super::super::shared_records::SharedCheckpointTransport::new(device)?;
            let maintenance = context
                .stored
                .as_ref()
                .map(MaintenancePlan::encode)
                .transpose()
                .map_err(catalog)?;
            let (dp_eod, mounted) = Box::pin(self.verify_paged_shared_prefix_for_ip(
                serial,
                route,
                epoch,
                reservation,
                context.base,
                context.source_proof,
                maintenance.as_deref(),
                &transport,
            ))
            .await?;
            if !admit() {
                return Ok(None);
            }
            transport.permit_mutations()?;
            // Recursive maintenance call is bounded by Some(strict scope).
            return Box::pin(self.checkpoint_deferred_maintenance_inner(
                serial,
                route,
                epoch,
                volume_id,
                reservation,
                &transport,
                MaintenancePurpose::Forced,
                admit,
                now,
                Some(RetainedIpCatchupScope {
                    origin: Some(StrictOrigin::PagedShared),
                    transport: &transport,
                    base: context.base,
                    plan_sha: context.source_proof,
                    dp_eod,
                }),
                Some(mounted),
            ))
            .await;
        }
        if strict_scope.is_none()
            && context.origin.is_none()
            && context.stored.is_none()
            && !context.base.incremental
            && force_ip
            && device.execution_guard().is_some()
            && crate::scsi::transport::shared_medium_evidence(device).is_ok()
        {
            let dp_eod = if copy_layout.is_some() {
                original_eod
            } else {
                let tr = self
                    .db
                    .create_trx()
                    .map_err(CatalogError::from)
                    .map_err(catalog)?;
                let tail = ordinary_ip_retained_eod_at(&tr, &context, epoch, false)
                    .await
                    .map_err(catalog)?;
                // This capability probe uses a separate read version.
                if tail.is_some() {
                    volume_write_binding::require_execution_at(
                        &tr,
                        context.namespace,
                        volume_id,
                        epoch,
                    )
                    .await
                    .map_err(catalog)?;
                }
                tail
            };
            if let Some(dp_eod) = dp_eod {
                if !admit() {
                    return Ok(None);
                }
                check_copy_grant()?;
                // Capability probes are read-only. Unsupported MAM or
                // append-only overwrite authorization remain on the
                // established ordinary, independently remounted path.
                let (handle, _lane) = crate::scsi::transport::pin_recovery_lane(device)?;
                let execution = device.execution_guard();
                let medium = crate::scsi::transport::shared_medium_evidence(device)?;
                let probe = || -> crate::error::Result<bool> {
                    Ok(!crate::tape::commands::TapeDrive::new(device)
                        .deferred_append_only_mode()?
                        && crate::ltfs::mam::Mam::with_partition(device, 0)
                            .read_vcr_deferred()?
                            .is_some_and(|v| crate::ltfs::mam::vcr_is_valid(&v)))
                };
                let supported = if copy_layout.is_some() {
                    probe()?
                } else {
                    probe().unwrap_or(false)
                };
                if device.guarded_handle_id() != Some(handle)
                    || device.execution_guard() != execution
                    || crate::scsi::transport::shared_medium_evidence(device)? != medium
                {
                    return Err(crate::error::TapeError::ReadIntegrity(
                        "普通 IP 追平原设备执行通道改变",
                    ));
                }
                if supported {
                    let transport =
                        super::super::super::shared_records::SharedCheckpointTransport::new(
                            device,
                        )?;
                    if !admit() {
                        return Ok(None);
                    }
                    return Box::pin(self.checkpoint_deferred_maintenance_inner(
                        serial,
                        route,
                        epoch,
                        volume_id,
                        reservation,
                        &transport,
                        purpose,
                        admit,
                        now,
                        Some(RetainedIpCatchupScope {
                            origin: None,
                            transport: &transport,
                            base: context.base,
                            plan_sha: context.source_proof,
                            dp_eod,
                        }),
                        None,
                    ))
                    .await;
                }
            }
        }
        match strict_scope {
            Some(scope)
                if context.origin == scope.origin
                    && (scope.origin.is_some() || context.stored.is_none())
                    && force_ip
                    && !context.base.incremental
                    && context.base == scope.base
                    && context.source_proof == scope.plan_sha
                    && (copy_layout.is_none() || original_eod == Some(scope.dp_eod))
                    && context
                        .stored
                        .as_ref()
                        .is_none_or(MaintenancePlan::ip_catchup) => {}
            None if context.origin.is_none() => {}
            _ => {
                return Err(crate::error::TapeError::ReadIntegrity(
                    "共享 IP 追平需要原同代计划及严格执行通道",
                ));
            }
        }
        // FDB preparation may have taken long enough for foreground work to
        // arrive. Only an unsealed operation may yield before physical I/O.
        if context.stored.is_none() && !admit() {
            return Ok(None);
        }
        check_copy_grant()?;
        if fresh_incremental
            && idle_sg
            && (execution.is_none()
                || device.execution_guard() != execution
                || crate::scsi::transport::shared_medium_evidence(device)?.is_some())
        {
            return Err(crate::error::TapeError::ReadIntegrity(
                "空闲 DP Full 原 SG 执行通道改变",
            ));
        }
        let request = MaintenanceRequest {
            copy_layout,
            fresh_incremental,
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            context: &context,
        };
        let admit_copy = || {
            let admitted = admit();
            check_copy_grant()?;
            Ok(admitted)
        };
        if let Some(scope) = strict_scope.filter(|scope| scope.origin.is_none()) {
            use crate::ltfs::volume::FullHeadRead;
            let lane = scope.transport;
            let access = match (context.fixed_paged, &purpose) {
                (false, MaintenancePurpose::OrdinaryHome(_))
                    if original_eod == Some(scope.dp_eod) =>
                {
                    FullHeadRead::OrdinaryHome
                }
                (false, _) => FullHeadRead::AfterLabel,
                (true, MaintenancePurpose::OrdinaryHome(_)) => FullHeadRead::FixedPagedHome,
                (true, _) => FullHeadRead::FixedPaged,
            };
            if let Some(prepared) = LtfsVolume::prepare_dp_first(
                lane,
                reservation,
                committed(context.base),
                scope.dp_eod,
                access,
                &context.original,
                context.source_proof,
            )? {
                let Some((plan, recorded)) = self
                    .seal_ip_copy(
                        request,
                        strict_scope,
                        admit_copy,
                        prepared.description().clone(),
                        scope.dp_eod,
                        access == FullHeadRead::OrdinaryHome,
                    )
                    .await?
                else {
                    return Ok(None);
                };
                let (volume, receipt) = prepared.commit(
                    &recorded,
                    || lane.permit_recovery_body_barrier(),
                    || lane.permit_mutations(),
                )?;
                return self
                    .settle_maintenance(request, strict_scope, volume, plan, receipt)
                    .await;
            }
            lane.permit_mutations()?;
        }
        let sealed_label = context
            .stored
            .as_ref()
            .and_then(MaintenancePlan::writer_label);
        let (mut volume, home_ip) = match verified_mount {
            Some(mounted) => (mounted, None),
            None if fresh_incremental => LtfsVolume::mount_incremental_maintenance(
                device,
                reservation,
                context.original.retained_ip,
                committed(context.base),
                body_layout.and_then(BodyLayout::dp_first_eod),
                match purpose {
                    MaintenancePurpose::OrdinaryHome(session) => session,
                    _ => None,
                },
            )?,
            None if copy_layout.is_some() || sealed_label.is_some() => (
                LtfsVolume::mount_ordinary_maintenance(
                    device,
                    reservation,
                    context.original.retained_ip,
                    committed(context.base),
                    context.stored.as_ref().map(|plan| &plan.description),
                )?,
                None,
            ),
            // Never bypass a conflicting DP label just because a fresh
            // attempt sealed its plan before reaching the original IP.
            None => (
                LtfsVolume::mount_recovery_labels(
                    device,
                    reservation,
                    context.stored.as_ref().is_some_and(|plan| {
                        plan.description.base.incremental && plan.description.updates_ip()
                    }) || (context.origin.is_none() && !context.base.incremental && force_ip),
                )?,
                None,
            ),
        };
        if let Some(digest) = sealed_label
            && <[u8; 32]>::from(Sha256::digest(volume.label().to_xml()?)) != digest
        {
            return Err(crate::error::TapeError::ReadIntegrity(
                "归槽恢复卷标与封存写驱不同",
            ));
        }
        // A sealed catch-up can resume under the idle policy as well. Two
        // matching physical labels alone cannot supersede the original layout.
        if ((context.fixed_paged
            || context
                .stored
                .as_ref()
                .is_some_and(|plan| plan.proof == PlanProof::OrdinaryHome))
            && volume.block_size() as usize != crate::tape::commands::BATCH_RECORD_BYTES)
            || body_layout.is_some_and(|layout| layout.block_size != volume.block_size())
        {
            return Err(crate::error::TapeError::ReadIntegrity(
                "维护恢复卷标块长与 FDB 原准入不同",
            ));
        }
        if body_layout
            .and_then(|layout| layout.current_eod)
            .is_some_and(|end| volume.recovery().dp.eod != end)
        {
            return Err(crate::error::TapeError::ReadIntegrity(
                "归槽原 DP 卷尾与 FDB 不符",
            ));
        }
        let current = volume.verified_deferred_recovery_index_construct()?;
        if let Some(scope) = strict_scope {
            scope.transport.check()?;
            if current != committed(scope.base) || volume.recovery().dp.eod != scope.dp_eod {
                return Err(crate::error::TapeError::ReadIntegrity(
                    "共享 IP 追平原 DP 或卷尾改变",
                ));
            }
        }

        if context.stored.is_none() && !force_ip {
            if current != committed(context.base) {
                return Err(crate::error::TapeError::ReadIntegrity(
                    "周期 DP Full 原物理索引与 FDB 不同",
                ));
            }
            let full_time = volume
                .recovery()
                .last_dp_full_time
                .as_deref()
                .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
                .ok_or(crate::error::TapeError::ReadIntegrity(
                    "周期 DP Full 原物理时间缺失或无效",
                ))?;
            let full_due = !(0..300).contains(&now.signed_duration_since(full_time).num_seconds());
            if !context.base.incremental || !full_due {
                return Ok(None);
            }
        }
        let (plan, receipt) = if let Some(plan) = context
            .stored
            .as_ref()
            .filter(|plan| plan.description.dp == current)
        {
            {
                let tr = self
                    .db
                    .create_trx()
                    .map_err(CatalogError::from)
                    .map_err(catalog)?;
                let fresh = context_at(&tr, serial, route, epoch, volume_id, reservation)
                    .await
                    .map_err(catalog)?;
                if fresh.as_ref() != Some(&context) {
                    return Err(catalog(CatalogError::Incomplete));
                }
                require_maintenance_write_at(&tr, &context, epoch)
                    .await
                    .map_err(catalog)?;
                request
                    .recheck_copy_at(&tr, &context, strict_scope, volume.recovery().dp.eod)
                    .await
                    .map_err(catalog)?;
            }
            let recorded = RecordedDeferredCheckpoint {
                description: plan.description.clone(),
                reservation,
            };
            let receipt = if plan.ip_catchup() {
                volume.recover_deferred_ip_catchup(
                    &recorded,
                    &context.original,
                    plan.proof == PlanProof::OrdinaryHome,
                )?
            } else if plan.description.base.incremental && plan.description.updates_ip() {
                volume.recover_incremental_home_pair(
                    &recorded,
                    &context.original,
                    sealed_label.is_some(),
                )?
            } else {
                volume.recover_completed_deferred_checkpoint(&recorded)?
            };
            (plan.clone(), receipt)
        } else if context.stored.is_none() && !context.base.incremental {
            let retained_scope = strict_scope
                .filter(|scope| matches!(scope.origin, None | Some(StrictOrigin::PagedShared)));
            let dp_eod = volume.recovery().dp.eod;
            let prepared = volume.prepare_deferred_ip_catchup(
                committed(context.base),
                &context.original,
                context.source_proof,
                retained_scope.map(|scope| scope.transport),
            )?;
            let Some((plan, recorded)) = self
                .seal_ip_copy(
                    request,
                    retained_scope,
                    admit_copy,
                    prepared.description().clone(),
                    dp_eod,
                    false,
                )
                .await?
            else {
                return Ok(None);
            };
            check_copy_grant()?;
            let receipt = prepared.commit(&recorded)?;
            (plan, receipt)
        } else {
            let time = context
                .stored
                .as_ref()
                .map(|plan| plan.description.update_time.clone())
                .unwrap_or_else(crate::ltfs::label::ltfs_time_now);
            let prepared = volume.prepare_deferred_ip_maintenance(
                committed(context.base),
                &context.original,
                context.source_proof,
                time,
                context
                    .stored
                    .as_ref()
                    .map_or(force_ip, |plan| plan.description.updates_ip()),
                home_ip,
            )?;
            let plan = MaintenancePlan {
                proof: if prepared.checks_ip_before_overwrite() {
                    PlanProof::WriterHome(Sha256::digest(volume.label().to_xml()?).into())
                } else {
                    context
                        .stored
                        .as_ref()
                        .map_or(PlanProof::Standard, |p| p.proof)
                },
                operation: context
                    .stored
                    .as_ref()
                    .map(|plan| plan.operation)
                    .unwrap_or_else(Uuid::new_v4),
                namespace: context.namespace,
                scan: context.scan,
                file_count: context.file_count,
                description: prepared.description().clone(),
            };
            let raw = plan.encode().map_err(catalog)?;
            {
                let tr = self
                    .db
                    .create_trx()
                    .map_err(CatalogError::from)
                    .map_err(catalog)?;
                let fresh = context_at(&tr, serial, route, epoch, volume_id, reservation)
                    .await
                    .map_err(catalog)?;
                if fresh.as_ref() != Some(&context)
                    || context
                        .stored
                        .as_ref()
                        .is_some_and(|stored| stored != &plan)
                {
                    return Err(catalog(CatalogError::Incomplete));
                }
                require_maintenance_write_at(&tr, &context, epoch)
                    .await
                    .map_err(catalog)?;
                if fresh_incremental {
                    volume_write_binding::require_review_tail_at(
                        &tr,
                        context.namespace,
                        context.base,
                        plan.description.body_end,
                    )
                    .await
                    .map_err(catalog)?;
                    let original = fresh
                        .as_ref()
                        .ok_or_else(|| catalog(CatalogError::Incomplete))?;
                    if Some(
                        Box::pin(body_layout_at(&tr, serial, original, epoch))
                            .await
                            .map_err(catalog)?,
                    ) != body_layout
                    {
                        return Err(catalog(CatalogError::Incomplete));
                    }
                }
                // A new foreground request wins until the exact plan is sealed.
                // An existing sealed plan must retain its original scope.
                if context.stored.is_none()
                    && (!self
                        .checkpoint_turn_at(&tr, serial, route, volume_id, epoch, !force_ip)
                        .await
                        .map_err(catalog)?
                        || !admit())
                {
                    return Ok(None);
                }
                tr.set(&active_volume::deferred_maintenance_key(volume_id), &raw);
                if !Self::commit_maintenance_seal(tr, serial, force_ip).await? {
                    return Ok(None);
                }
            }
            let sealed = SealedDeferredCheckpoint { prepared };
            // The original writer may defer its IP check until after the
            // DP barrier. The sealed plan never authorizes a blind overwrite.
            // A takeover may have verified the old IP at mount. Its v6
            // plan still requires both labels if the final VCR is unusable.
            let fresh_incremental_home = ordinary_home && fresh_incremental;
            let receipt = if fresh_incremental_home || plan.writer_label().is_some() {
                volume.commit_incremental_home_pair(
                    &sealed,
                    fresh_incremental_home,
                    plan.writer_label().map(|_| &context.original.retained_ip),
                )?
            } else {
                volume.commit_continuous_deferred_checkpoint(&sealed, true)?
            };
            (plan, receipt)
        };
        self.settle_maintenance(request, strict_scope, volume, plan, receipt)
            .await
    }

    async fn seal_ip_copy(
        &self,
        request: MaintenanceRequest<'_>,
        retained_scope: Option<RetainedIpCatchupScope<'_, '_>>,
        admit: impl FnOnce() -> crate::error::Result<bool>,
        description: DeferredCheckpointDescription,
        dp_eod: u64,
        deferred_ordinary_labels: bool,
    ) -> crate::error::Result<Option<(MaintenancePlan, RecordedDeferredCheckpoint)>> {
        let MaintenanceRequest {
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            context,
            ..
        } = request;
        let catalog = |error: CatalogError| crate::error::TapeError::Catalog(error.to_string());
        let plan = MaintenancePlan {
            proof: if deferred_ordinary_labels {
                PlanProof::OrdinaryHome
            } else if context.fixed_paged {
                PlanProof::FixedPaged
            } else {
                PlanProof::Standard
            },
            operation: Uuid::new_v4(),
            namespace: context.namespace,
            scan: context.scan,
            file_count: context.file_count,
            description,
        };
        let raw = plan.encode().map_err(catalog)?;
        {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            let fresh = context_at(&tr, serial, route, epoch, volume_id, reservation)
                .await
                .map_err(catalog)?;
            if fresh.as_ref() != Some(context) {
                return Err(catalog(CatalogError::Incomplete));
            }
            require_maintenance_write_at(&tr, context, epoch)
                .await
                .map_err(catalog)?;
            request
                .recheck_copy_at(&tr, context, retained_scope, dp_eod)
                .await
                .map_err(catalog)?;
            if let Some(scope) = retained_scope.filter(|scope| scope.origin.is_none()) {
                scope.transport.check()?;
            }
            if !self
                .checkpoint_turn_at(&tr, serial, route, volume_id, epoch, false)
                .await
                .map_err(catalog)?
                || !admit()?
            {
                return Ok(None);
            }
            tr.set(&active_volume::deferred_maintenance_key(volume_id), &raw);
            #[cfg(test)]
            if CONFLICT_IP_SEAL.lock().unwrap().remove(&volume_id) {
                // A concurrent write to the observed empty key conflicts with
                // this seal without changing the stored checkpoint.
                let concurrent = self.db.create_trx().unwrap();
                let key = active_volume::deferred_maintenance_key(volume_id);
                assert!(concurrent.get(&key, false).await.unwrap().is_none());
                concurrent.clear(&key);
                concurrent.commit().await.unwrap();
            }
            if !Self::commit_maintenance_seal(tr, serial, true).await? {
                return Ok(None);
            }
        }
        let recorded = RecordedDeferredCheckpoint {
            description: plan.description.clone(),
            reservation,
        };
        if let Some(scope) = retained_scope.filter(|scope| scope.origin.is_none()) {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            let fresh = context_at(&tr, serial, route, epoch, volume_id, reservation)
                .await
                .map_err(catalog)?
                .ok_or_else(|| catalog(CatalogError::Incomplete))?;
            let mut expected = context.clone();
            expected.stored = Some(plan.clone());
            if fresh != expected {
                return Err(catalog(CatalogError::Incomplete));
            }
            require_maintenance_write_at(&tr, &fresh, epoch)
                .await
                .map_err(catalog)?;
            request
                .recheck_copy_at(&tr, &fresh, retained_scope, dp_eod)
                .await
                .map_err(catalog)?;
            scope.transport.check()?;
        }
        Ok(Some((plan, recorded)))
    }

    async fn settle_maintenance(
        &self,
        request: MaintenanceRequest<'_>,
        strict_scope: Option<RetainedIpCatchupScope<'_, '_>>,
        mut volume: LtfsVolume<'_>,
        plan: MaintenancePlan,
        receipt: VerifiedDeferredCheckpoint,
    ) -> crate::error::Result<Option<MaintenanceCompletion>> {
        let MaintenanceRequest {
            fresh_incremental,
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            context,
            ..
        } = request;
        let catalog = |error: CatalogError| crate::error::TapeError::Catalog(error.to_string());
        if receipt.description() != &plan.description
            || receipt.reservation() != reservation
            || receipt.file_count() != plan.file_count
        {
            return Err(catalog(CatalogError::Corrupt("周期 Full 实际检查点不同")));
        }
        let end_witness = if let Some(scope) = strict_scope {
            scope.transport.check()?;
            if !plan.ip_catchup()
                || receipt.description().dp != committed(scope.base)
                || receipt.description().source_proof != scope.plan_sha
                || receipt.dp_eod() != scope.dp_eod
            {
                return Err(crate::error::TapeError::ReadIntegrity(
                    "共享 IP 追平原 DP 卷尾不同",
                ));
            }
            let witness = volume.shared_verified_checkpoint_witness(&receipt)?;
            if scope.origin.is_some() {
                volume.verify_shared_checkpoint_vci(
                    receipt.description(),
                    receipt.dp_eod(),
                    &witness,
                )?;
            }
            Some(witness)
        } else if fresh_incremental
            || matches!(
                plan.proof,
                PlanProof::WriterHome(_) | PlanProof::OrdinaryHome
            )
        {
            // Recovered v6/v7 attempts also pin their own readback through FDB.
            // SG has no controller lease to export to UNLOAD, but must
            // still hold its original local permission at FDB settlement.
            Some(volume.shared_verified_checkpoint_witness(&receipt)?)
        } else {
            None
        };
        let raw = plan.encode().map_err(catalog)?;
        let settled = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            let fresh = context_at(&tr, serial, route, epoch, volume_id, reservation)
                .await
                .map_err(catalog)?;
            let fresh = fresh.ok_or_else(|| catalog(CatalogError::Incomplete))?;
            if fresh.stored.as_ref() != Some(&plan) {
                return Err(catalog(CatalogError::Incomplete));
            }
            require_maintenance_write_at(&tr, &fresh, epoch)
                .await
                .map_err(catalog)?;
            request
                .recheck_copy_at(&tr, &fresh, strict_scope, receipt.dp_eod())
                .await
                .map_err(catalog)?;
            active_volume::record_deferred_maintenance_at(
                &tr,
                serial,
                plan.description.base.into(),
                plan.description.dp.into(),
                plan.operation,
                plan.scan,
                plan.file_count,
                &raw,
                plan.ip_catchup(),
                !plan.description.updates_ip(),
            )
            .await
            .map_err(catalog)?;
            volume_write_binding::record_deferred_append_tail_at(
                &tr,
                context.namespace,
                epoch,
                plan.description.dp.into(),
                receipt.dp_eod(),
            )
            .await
            .map_err(catalog)?;
            let _end_pin = match (strict_scope, end_witness.as_ref()) {
                (Some(scope), Some(witness)) => {
                    scope.transport.check()?;
                    witness.check(scope.transport)?;
                    None
                }
                (None, Some(witness)) => Some(volume.pin_checkpoint_end(witness)?),
                _ => None,
            };
            receipt.check_partition_proof()?;
            tr.commit()
                .await
                .map_err(foundationdb::FdbError::from)
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            SettledDeferredCheckpoint {
                description: plan.description,
                reservation,
            }
        };
        volume.finish_deferred_checkpoint(&settled)?;
        // The original lane alone never exports a position. The receipt
        // must carry its own physical end from this fresh attempt.
        Ok(Some(MaintenanceCompletion {
            index: settled.description().dp.into(),
            dp_only: !settled.description().updates_ip(),
            unload_end: end_witness
                .filter(|_| context.stored.is_none() && settled.description().updates_ip())
                .and_then(|end| receipt.into_unload_end(end)),
        }))
    }
}
