//! A volume's settled incremental debt is cleared by a separately sealed
//! Full DP and IP checkpoint. There is no new body or file-count change.
use super::*;

// Old readers must refuse a sealed plan that can precede the first
// physical label read. V3 remains readable and is never upgraded on retry.
const FIXED_PAGED_IP: u8 = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
struct MaintenancePlan {
    fixed_paged_ip: bool,
    operation: Uuid,
    namespace: Uuid,
    scan: Uuid,
    file_count: u64,
    description: DeferredCheckpointDescription,
}

impl MaintenancePlan {
    fn ip_catchup(&self) -> bool {
        self.description.base == self.description.dp
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let plan = &self.description;
        if (self.fixed_paged_ip && !self.ip_catchup())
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
        let mut payload = vec![if !plan.updates_ip() {
            4
        } else if self.fixed_paged_ip {
            FIXED_PAGED_IP
        } else if self.ip_catchup() {
            3
        } else if plan.base.incremental {
            1
        } else {
            2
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
            (323, Some(1..=3 | FIXED_PAGED_IP)) | (435, Some(4))
        ) {
            return Err(corrupt());
        }
        let plan = Self {
            fixed_paged_ip: raw[32] == FIXED_PAGED_IP,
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

struct MaintenanceOrigin {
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
    // A validated typed leader decodes through new_deferred_paged_visibility_group,
    // which binds a 512 KiB record size. Other original formats need the actual
    // DP label before their first index read. Shared plans use their own path.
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
    let raw = match tr
        .get(
            &active_volume::deferred_ip_catchup_history_key(index),
            false,
        )
        .await?
    {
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
        || (plan.fixed_paged_ip && !original.fixed_paged)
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
        (plan.fixed_paged_ip && !history.fixed_paged)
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
    let Some(end) = raw.len().checked_sub(8) else {
        return Ok(None);
    };
    let eod = read_u64(&raw[end..]);
    if !volume_write_binding::append_tail(epoch, context.base, eod)
        .is_ok_and(|expected| raw.as_ref() == expected.as_slice())
    {
        return Ok(None);
    }
    volume_write_binding::require_execution_at(
        tr,
        context.namespace,
        context.base.volume_uuid,
        epoch,
    )
    .await?;
    Ok(Some(eod))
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
    serial: &'a str,
    route: ActiveLibraryRoute,
    epoch: u64,
    volume_id: Uuid,
    reservation: ReservationKey,
    context: &'a Context,
}

#[derive(Clone, Copy, PartialEq)]
enum MaintenancePurpose {
    Idle,
    Forced,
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
        self.checkpoint_ip_for_unload(serial, route, epoch, volume_id, reservation, device, admit)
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
                MaintenancePurpose::Forced,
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
        let force_ip = purpose != MaintenancePurpose::Idle;
        #[cfg(not(test))]
        if device.execution_guard().is_none() {
            return Err(crate::error::TapeError::Refused {
                reason: "周期 Full 检查点需要逐命令执行许可".into(),
            });
        }
        let catalog = |error: CatalogError| crate::error::TapeError::Catalog(error.to_string());
        let context = {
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
            require_quiet(&tr, &context).await.map_err(catalog)?;
            context
        };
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
            let dp_eod = {
                let tr = self
                    .db
                    .create_trx()
                    .map_err(CatalogError::from)
                    .map_err(catalog)?;
                ordinary_ip_retained_eod_at(&tr, &context, epoch)
                    .await
                    .map_err(catalog)?
            };
            if let Some(dp_eod) = dp_eod {
                if !admit() {
                    return Ok(None);
                }
                // Capability probes are read-only. Unsupported MAM or
                // append-only overwrite authorization remain on the
                // established ordinary, independently remounted path.
                let (handle, _lane) = crate::scsi::transport::pin_recovery_lane(device)?;
                let execution = device.execution_guard();
                let medium = crate::scsi::transport::shared_medium_evidence(device)?;
                let supported = crate::tape::commands::TapeDrive::new(device)
                    .deferred_append_only_mode()
                    .is_ok_and(|append_only| !append_only)
                    && crate::ltfs::mam::Mam::with_partition(device, 0)
                        .read_vcr_deferred()
                        .is_ok_and(|vcr| vcr.is_some_and(|v| crate::ltfs::mam::vcr_is_valid(&v)));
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
        let request = MaintenanceRequest {
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            context: &context,
        };
        if let Some(scope) = strict_scope.filter(|scope| scope.origin.is_none()) {
            let lane = scope.transport;
            if let Some(prepared) = LtfsVolume::prepare_dp_first(
                lane,
                reservation,
                committed(context.base),
                scope.dp_eod,
                context.fixed_paged,
                &context.original,
                context.source_proof,
            )? {
                let Some((plan, recorded)) = self
                    .seal_ip_copy(request, strict_scope, admit, prepared.description().clone())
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
        let mut volume = match verified_mount {
            Some(mounted) => mounted,
            // Never bypass a conflicting DP label just because a fresh
            // attempt sealed its plan before reaching the original IP.
            None => LtfsVolume::mount_recovery_labels(
                device,
                reservation,
                context.origin.is_none() && !context.base.incremental && force_ip,
            )?,
        };
        // A sealed catch-up can resume under the idle policy as well. Two
        // matching physical labels alone cannot supersede the original layout.
        if context.fixed_paged
            && volume.block_size() as usize != crate::tape::commands::BATCH_RECORD_BYTES
        {
            return Err(crate::error::TapeError::ReadIntegrity(
                "维护恢复卷标块长与 FDB 原分页准入不同",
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
                require_quiet(&tr, &context).await.map_err(catalog)?;
            }
            let recorded = RecordedDeferredCheckpoint {
                description: plan.description.clone(),
                reservation,
            };
            let receipt = if plan.ip_catchup() {
                volume.recover_deferred_ip_catchup(&recorded, &context.original)?
            } else {
                volume.recover_completed_deferred_checkpoint(&recorded)?
            };
            (plan.clone(), receipt)
        } else if context.stored.is_none() && !context.base.incremental {
            let retained_scope = strict_scope
                .filter(|scope| matches!(scope.origin, None | Some(StrictOrigin::PagedShared)));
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
                    admit,
                    prepared.description().clone(),
                )
                .await?
            else {
                return Ok(None);
            };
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
            )?;
            let plan = MaintenancePlan {
                fixed_paged_ip: false,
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
                require_quiet(&tr, &context).await.map_err(catalog)?;
                // A new foreground request wins until the exact plan is sealed.
                // An existing sealed plan must retain its original scope.
                if context.stored.is_none() && !admit() {
                    return Ok(None);
                }
                tr.set(&active_volume::deferred_maintenance_key(volume_id), &raw);
                tr.commit()
                    .await
                    .map_err(foundationdb::FdbError::from)
                    .map_err(CatalogError::from)
                    .map_err(catalog)?;
            }
            let sealed = SealedDeferredCheckpoint { prepared };
            // The exact old DP and retained IP were independently read in
            // prepare_deferred_ip_maintenance under this same guarded session.
            let receipt = volume.commit_continuous_deferred_checkpoint(&sealed, true)?;
            (plan, receipt)
        };
        self.settle_maintenance(request, strict_scope, volume, plan, receipt)
            .await
    }

    async fn seal_ip_copy(
        &self,
        request: MaintenanceRequest<'_>,
        retained_scope: Option<RetainedIpCatchupScope<'_, '_>>,
        admit: &mut dyn FnMut() -> bool,
        description: DeferredCheckpointDescription,
    ) -> crate::error::Result<Option<(MaintenancePlan, RecordedDeferredCheckpoint)>> {
        let MaintenanceRequest {
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            context,
        } = request;
        let catalog = |error: CatalogError| crate::error::TapeError::Catalog(error.to_string());
        let plan = MaintenancePlan {
            fixed_paged_ip: context.fixed_paged,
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
            require_quiet(&tr, context).await.map_err(catalog)?;
            if let Some(scope) = retained_scope.filter(|scope| scope.origin.is_none()) {
                if ordinary_ip_retained_eod_at(&tr, context, epoch)
                    .await
                    .map_err(catalog)?
                    != Some(scope.dp_eod)
                {
                    return Err(catalog(CatalogError::Incomplete));
                }
                scope.transport.check()?;
            }
            if !admit() {
                return Ok(None);
            }
            tr.set(&active_volume::deferred_maintenance_key(volume_id), &raw);
            tr.commit()
                .await
                .map_err(foundationdb::FdbError::from)
                .map_err(CatalogError::from)
                .map_err(catalog)?;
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
            if fresh != expected
                || ordinary_ip_retained_eod_at(&tr, &fresh, epoch)
                    .await
                    .map_err(catalog)?
                    != Some(scope.dp_eod)
            {
                return Err(catalog(CatalogError::Incomplete));
            }
            require_quiet(&tr, &fresh).await.map_err(catalog)?;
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
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            context,
        } = request;
        let catalog = |error: CatalogError| crate::error::TapeError::Catalog(error.to_string());
        if receipt.description() != &plan.description
            || receipt.reservation() != reservation
            || receipt.file_count() != plan.file_count
        {
            return Err(catalog(CatalogError::Corrupt("周期 Full 实际检查点不同")));
        }
        let shared_witness = if let Some(scope) = strict_scope {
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
            require_quiet(&tr, &fresh).await.map_err(catalog)?;
            if let Some(scope) = strict_scope.filter(|scope| scope.origin.is_none()) {
                if ordinary_ip_retained_eod_at(&tr, &fresh, epoch)
                    .await
                    .map_err(catalog)?
                    != Some(scope.dp_eod)
                {
                    return Err(catalog(CatalogError::Incomplete));
                }
            }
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
            if let (Some(scope), Some(witness)) = (strict_scope, shared_witness.as_ref()) {
                scope.transport.check()?;
                witness.check(scope.transport)?;
            }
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
        // Do not export a position for a resumed plan or a remount.
        // The witness predates the FDB commit and binds the physical receipt.
        Ok(Some(MaintenanceCompletion {
            index: settled.description().dp.into(),
            dp_only: !settled.description().updates_ip(),
            unload_end: shared_witness
                .filter(|_| context.stored.is_none())
                .and_then(|end| receipt.into_unload_end(end)),
        }))
    }
}
