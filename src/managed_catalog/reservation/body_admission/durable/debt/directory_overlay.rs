//! Immutable new-file directory pages under one original visibility marker.
//! Typed readers authenticate the complete group through its original locators.
//! The isolated discarded projection and its mutation hooks are test-only.
use super::*;
use crate::scsi::transport::{GuardedLaneScope, ScsiTransport};
mod materialization;
pub(in crate::managed_catalog) mod typed;
type Rows = Vec<(Vec<u8>, Vec<u8>)>;

/// Keep the verified original append lane pinned across directory staging
/// and activation. Capture only after the original registered body has been
/// physically established under the current writer.
pub(in crate::managed_catalog) struct TypedPublicationLane<'a> {
    device: &'a dyn ScsiTransport,
    _pin: GuardedLaneScope<'a>,
    handle: Uuid,
    execution: (u64, usize),
    session: u64,
    medium: Option<[u8; 32]>,
    source: [u8; 32],
    later_prefix: Option<&'a super::later_recovery::LaterRecoveryPrefix>,
}

impl<'a> TypedPublicationLane<'a> {
    pub(in crate::managed_catalog) fn capture(
        device: &'a dyn ScsiTransport,
        source: [u8; 32],
    ) -> Result<Self> {
        let handle = device
            .guarded_handle_id()
            .ok_or(CatalogError::OwnerFenced)?;
        let pin = device
            .pin_guarded_lane(Some(handle))
            .map_err(|_| CatalogError::OwnerFenced)?;
        let lane = Self {
            device,
            _pin: pin,
            handle,
            execution: device.execution_guard().ok_or(CatalogError::OwnerFenced)?,
            session: device.session_epoch().ok_or(CatalogError::OwnerFenced)?,
            medium: device.medium_change_token(),
            source,
            later_prefix: None,
        };
        lane.check()?;
        Ok(lane)
    }

    pub(in crate::managed_catalog::reservation::body_admission::durable) fn with_later_prefix(
        mut self,
        prefix: &'a super::later_recovery::LaterRecoveryPrefix,
    ) -> Self {
        self.later_prefix = Some(prefix);
        self
    }

    async fn require_later_prefix_at(&self, tr: &Transaction) -> Result<()> {
        if let Some(prefix) = self.later_prefix {
            prefix.require_current_at(tr).await?;
        }
        Ok(())
    }

    fn require_members(&self, members: &[(DurableBodyEvidence, IndexDebt)]) -> Result<()> {
        let refs = members
            .iter()
            .map(|(proof, debt)| (proof, debt))
            .collect::<Vec<_>>();
        if ordered_source_proof(&refs)? != self.source {
            return Err(CatalogError::Corrupt("分页发布原正文证明不同"));
        }
        self.check()
    }

    fn check(&self) -> Result<()> {
        if self.device.guarded_handle_id() != Some(self.handle)
            || self.device.execution_guard() != Some(self.execution)
            || self.device.session_epoch() != Some(self.session)
            || self.device.medium_change_token() != self.medium
        {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(())
    }
}

/// An untyped RYW fixture puts ordinary rows in a transaction that it never
/// commits. No actual canonical source may use that live-original exception.
#[cfg(test)]
struct ProjectionAuthority {
    transaction: usize,
    members: Vec<ActiveFileIntent>,
}
#[cfg(test)]
tokio::task_local! {
    static PROJECTION: ProjectionAuthority;
}

#[cfg(test)]
pub(in crate::managed_catalog) fn require_projected_member(
    tr: &Transaction,
    original: &ActiveFileIntent,
) -> Result<()> {
    if PROJECTION
        .try_with(|authority| {
            authority.transaction == std::ptr::from_ref(tr) as usize
                && authority.members.contains(original)
        })
        .unwrap_or(false)
    {
        return Ok(());
    }
    Err(CatalogError::Incomplete)
}

#[cfg(test)]
async fn projected_read<T>(
    tr: &Transaction,
    members: &[(DurableBodyEvidence, IndexDebt)],
    read: impl std::future::Future<Output = T>,
) -> T {
    let authority = ProjectionAuthority {
        transaction: std::ptr::from_ref(tr) as usize,
        members: members
            .iter()
            .map(|(proof, _)| proof.admission.original.clone())
            .collect(),
    };
    PROJECTION.scope(authority, read).await
}

// Measure the actual proof entry points only in the scoped test snapshot.
// Independent test tasks cannot contribute to another snapshot's counts.
#[cfg(test)]
tokio::task_local! {
    static VALIDATION_COUNTS: std::cell::Cell<[usize; 2]>;
}

#[cfg(test)]
fn count_snapshot_validation(index: usize) {
    let _ = VALIDATION_COUNTS.try_with(|counts| {
        let mut value = counts.get();
        value[index] += 1;
        counts.set(value);
    });
}

#[cfg(test)]
pub(super) fn count_group_load() {
    count_snapshot_validation(0);
}

#[cfg(test)]
pub(in crate::managed_catalog) fn count_member_validation() {
    count_snapshot_validation(1);
}

#[cfg(test)]
pub(in crate::managed_catalog) async fn measure_snapshot<T>(
    future: impl std::future::Future<Output = T>,
) -> (T, [usize; 2]) {
    VALIDATION_COUNTS
        .scope(std::cell::Cell::new([0; 2]), async {
            let result = future.await;
            (result, VALIDATION_COUNTS.with(std::cell::Cell::get))
        })
        .await
}

const SUBTYPE: u8 = 24;
const MAX_PAGE_BYTES: usize = 64 * 1024;
const MAX_MEMBER_ROWS: usize = 16;
const ROOT_DOMAIN: &[u8] = b"tape-rs/deferred-directory-root/1";
const PAGE_DOMAIN: &[u8] = b"tape-rs/deferred-directory-page/1";
const MARKER_DOMAIN: &[u8] = b"tape-rs/deferred-directory-marker/1";

fn prefix(leader: &ActiveFileIntent) -> Vec<u8> {
    super::super::record_key_for(leader, SUBTYPE)
}
fn root_key(leader: &ActiveFileIntent) -> Vec<u8> {
    [prefix(leader).as_slice(), b"r"].concat()
}
fn marker_key(leader: &ActiveFileIntent) -> Vec<u8> {
    [prefix(leader).as_slice(), b"m"].concat()
}
fn page_prefix(leader: &ActiveFileIntent) -> Vec<u8> {
    [prefix(leader).as_slice(), b"p"].concat()
}
fn page_key(leader: &ActiveFileIntent, ordinal: usize) -> Vec<u8> {
    [
        page_prefix(leader).as_slice(),
        &(ordinal as u16).to_be_bytes(),
    ]
    .concat()
}
fn seal(domain: &[u8], key: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut raw = Sha256::new()
        .chain_update(domain)
        .chain_update(key)
        .chain_update(payload)
        .finalize()
        .to_vec();
    raw.extend_from_slice(payload);
    raw
}
fn open<'a>(domain: &[u8], key: &[u8], raw: &'a [u8]) -> Result<&'a [u8]> {
    if raw.len() < 32 || raw != seal(domain, key, &raw[32..]) {
        return Err(CatalogError::Corrupt("实验分页目录封印不同"));
    }
    Ok(&raw[32..])
}
fn encode_page(leader: &ActiveFileIntent, ordinal: usize, rows: &Rows) -> Result<Vec<u8>> {
    if rows.is_empty()
        || rows.len() > MAX_MEMBER_ROWS
        || rows.windows(2).any(|pair| pair[0].0 >= pair[1].0)
    {
        return Err(CatalogError::Invalid("实验分页目录成员原键数或顺序无效"));
    }
    let mut bytes = vec![1];
    bytes.extend_from_slice(
        &serde_json::to_vec(rows).map_err(|_| CatalogError::Invalid("实验分页目录编码失败"))?,
    );
    let raw = seal(PAGE_DOMAIN, &page_key(leader, ordinal), &bytes);
    if raw.len() > MAX_PAGE_BYTES {
        return Err(CatalogError::Invalid("实验分页目录单成员页超限"));
    }
    Ok(raw)
}
fn decode_page(leader: &ActiveFileIntent, ordinal: usize, raw: &[u8]) -> Result<Rows> {
    let payload = open(PAGE_DOMAIN, &page_key(leader, ordinal), raw)?;
    if raw.len() > MAX_PAGE_BYTES || payload.first() != Some(&1) {
        return Err(CatalogError::Corrupt("实验分页目录成员页版本或长度不同"));
    }
    let rows: Rows = serde_json::from_slice(&payload[1..])
        .map_err(|_| CatalogError::Corrupt("实验分页目录成员页损坏"))?;
    if rows.is_empty() || raw != encode_page(leader, ordinal, &rows)? {
        return Err(CatalogError::Corrupt("实验分页目录成员页不同"));
    }
    Ok(rows)
}

struct Plan {
    root: Vec<u8>,
    pages: Vec<Vec<u8>>,
}

impl Plan {
    fn build(leader: &ActiveFileIntent, source: [u8; 32], pages: Vec<Vec<u8>>) -> Result<Self> {
        if pages.is_empty() || pages.len() > super::super::super::MAX_PAGED_GROUP_FILES {
            return Err(CatalogError::Invalid("实验分页目录成员数超限"));
        }
        let mut root = vec![1];
        root.extend_from_slice(&source);
        root.extend_from_slice(&(pages.len() as u16).to_be_bytes());
        for page in &pages {
            root.extend_from_slice(&Sha256::digest(page));
        }
        Ok(Self {
            root: seal(ROOT_DOMAIN, &root_key(leader), &root),
            pages,
        })
    }

    async fn staged_at(tr: &Transaction, leader: &ActiveFileIntent) -> Result<Option<Self>> {
        let Some(root) = tr.get(&root_key(leader), false).await? else {
            if !read_page(tr, &page_prefix(leader), None, 1, false)
                .await?
                .items
                .is_empty()
            {
                return Err(CatalogError::Corrupt("实验分页目录缺少原根"));
            }
            return Ok(None);
        };
        let payload = open(ROOT_DOMAIN, &root_key(leader), &root)?;
        let invalid = || CatalogError::Corrupt("实验分页目录原根无效");
        if payload.len() < 35 || payload[0] != 1 {
            return Err(invalid());
        }
        let count = u16::from_be_bytes(payload[33..35].try_into().expect("checked root")) as usize;
        if count == 0
            || count > super::super::super::MAX_PAGED_GROUP_FILES
            || payload.len() != 35 + 32 * count
        {
            return Err(invalid());
        }
        let rows = read_page(
            tr,
            &page_prefix(leader),
            None,
            super::super::super::MAX_PAGED_GROUP_FILES + 1,
            false,
        )
        .await?;
        if rows.next.is_some() || rows.items.len() > count {
            return Err(invalid());
        }
        let mut pages = Vec::with_capacity(rows.items.len());
        for (ordinal, (key, value)) in rows.items.into_iter().enumerate() {
            if key != page_key(leader, ordinal)
                || Sha256::digest(&value)[..] != payload[35 + ordinal * 32..35 + (ordinal + 1) * 32]
            {
                return Err(invalid());
            }
            decode_page(leader, ordinal, &value)?;
            pages.push(value);
        }
        Ok(Some(Self {
            root: root.to_vec(),
            pages,
        }))
    }

    fn marker(&self, leader: &ActiveFileIntent) -> Vec<u8> {
        seal(MARKER_DOMAIN, &marker_key(leader), &self.root)
    }
}

/// Authenticate the bounded group's marker and original locator set without
/// scanning any previous volume group. The caller independently checks its
/// original reservation/claims and durable body proof.
pub(in crate::managed_catalog::reservation::body_admission) async fn require_frontier_marker_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    members: &[(DurableBodyEvidence, IndexDebt)],
) -> Result<Vec<u8>> {
    let references = typed::existing_at(tr, leader, members)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let plan = Plan::staged_at(tr, leader)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let refs = members
        .iter()
        .map(|(proof, debt)| (proof, debt))
        .collect::<Vec<_>>();
    let expected = Plan::build(leader, ordered_source_proof(&refs)?, plan.pages)?;
    references.require_plan(&expected)?;
    let marker = expected.marker(leader);
    if tr.get(&marker_key(leader), false).await?.as_deref() != Some(marker.as_slice()) {
        return Err(CatalogError::Corrupt("分页前沿可见标记不同"));
    }
    Ok(marker)
}

pub(super) async fn require_archived_frontier_marker_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    members: &[(DurableBodyEvidence, IndexDebt)],
) -> Result<Vec<u8>> {
    let plan = Plan::staged_at(tr, leader)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let refs = members
        .iter()
        .map(|(proof, debt)| (proof, debt))
        .collect::<Vec<_>>();
    let expected = Plan::build(leader, ordered_source_proof(&refs)?, plan.pages)?;
    if expected.root != plan.root {
        return Err(CatalogError::Corrupt("分页历史目录根不同"));
    }
    let marker = expected.marker(leader);
    if tr.get(&marker_key(leader), false).await?.as_deref() != Some(marker.as_slice()) {
        return Err(CatalogError::Corrupt("分页历史前沿可见标记不同"));
    }
    Ok(marker)
}

/// Prepare original directory pages without logical writes. Every bounded
/// batch shares a read version; activation revalidates the complete group.
#[cfg(test)]
async fn prepare_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: crate::scsi::reservation::ReservationKey,
) -> Result<Plan> {
    let members = load_ordered_group(tr, leader)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    prepare_members_at(tr, leader, &members, route, epoch, reservation).await
}

async fn prepare_members_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    members: &[(DurableBodyEvidence, IndexDebt)],
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: crate::scsi::reservation::ReservationKey,
) -> Result<Plan> {
    if members.is_empty()
        || members[0].0.admission.original != *leader
        || members.iter().any(|(proof, _)| {
            !proof.admission.paged_visibility
                || !proof.admission.paged_registration
                || proof.admission.route != route
        })
    {
        return Err(CatalogError::Invalid("分页目录需要原 v9 准入"));
    }
    let admissions = members
        .iter()
        .map(|(proof, _)| &proof.admission)
        .collect::<Vec<_>>();
    super::super::super::require_exact_group_at(tr, &admissions).await?;
    let refs = members
        .iter()
        .map(|(proof, debt)| (proof, debt))
        .collect::<Vec<_>>();
    let source = ordered_source_proof(&refs)?;
    let references = typed::existing_at(tr, leader, members).await?;
    let mut pages = Vec::with_capacity(members.len());
    let mut keys = std::collections::HashSet::new();
    for (batch, chunk) in members.chunks(4).enumerate() {
        let mut pending = Vec::with_capacity(chunk.len());
        for (offset, (proof, debt)) in chunk.iter().enumerate() {
            let ordinal = batch * 4 + offset;
            let expected = references
                .as_ref()
                .map(|refs| refs.rows[ordinal].as_slice());
            pending.push(async move {
                let attributes = NodeAttributes::from_file(&debt.file)?;
                let mut rows = Rows::new();
                if debt
                    .publish_single_at::<true>(
                        proof,
                        tr,
                        &attributes,
                        Some((route, epoch, reservation)),
                        Some(&mut rows),
                        expected,
                    )
                    .await?
                    != PublishOutcome::Applied(1)
                {
                    return Err(CatalogError::Incomplete);
                }
                rows.sort_by(|a, b| a.0.cmp(&b.0));
                Ok(rows)
            });
        }
        for rows in futures_util::future::try_join_all(pending).await? {
            if rows.iter().any(|(key, _)| !keys.insert(key.clone())) {
                return Err(CatalogError::Invalid("分页目录成员变更键冲突"));
            }
            pages.push(encode_page(leader, pages.len(), &rows)?);
        }
    }
    let plan = Plan::build(leader, source, pages)?;
    if let Some(references) = references {
        references.require_plan(&plan)?;
    }
    Ok(plan)
}

/// Validate the registered original together with any exact pending locator
/// set. This requires no uploaded object attributes and makes no mutations.
pub(in crate::managed_catalog::reservation::body_admission::durable) async fn require_pending_typed_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    members: &[(DurableBodyEvidence, IndexDebt)],
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: crate::scsi::reservation::ReservationKey,
) -> Result<()> {
    if members
        .first()
        .is_none_or(|(proof, _)| proof.admission.original != *leader)
        || members
            .iter()
            .any(|(proof, _)| !proof.admission.paged_visibility || proof.admission.route != route)
        || tr.get(&marker_key(leader), false).await?.is_some()
    {
        return Err(CatalogError::Incomplete);
    }
    super::super::checkpoint::require_no_unregistered_checkpoint_at(tr, leader).await?;
    let admissions = members
        .iter()
        .map(|(proof, _)| &proof.admission)
        .collect::<Vec<_>>();
    super::super::super::require_exact_group_at(tr, &admissions).await?;
    volume_write_binding::require_execution_at(tr, leader.namespace, leader.volume_id, epoch)
        .await?;
    let references = typed::existing_at(tr, leader, members).await?;
    for (ordinal, (proof, _)) in members.iter().enumerate() {
        let op = op_key(
            proof.receipt.namespace,
            proof.receipt.request_epoch,
            proof.receipt.operation_id,
        );
        let expected = references.as_ref().and_then(|refs| {
            refs.rows[ordinal]
                .iter()
                .find(|(key, _)| *key == op)
                .map(|(_, value)| value.as_slice())
        });
        proof
            .require_recovered_registration_with_terminal_at(
                tr,
                route,
                epoch,
                reservation,
                expected,
            )
            .await?;
    }
    Ok(())
}

pub(in crate::managed_catalog::reservation::body_admission::durable) async fn typed_marker_absent_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
) -> Result<bool> {
    Ok(tr.get(&marker_key(leader), false).await?.is_none())
}

/// Registration recovery cannot consume a directory overlay left by an
/// unrelated or contradictory later phase.
pub(super) async fn require_no_directory_overlay_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
) -> Result<()> {
    if Plan::staged_at(tr, leader).await?.is_some() || !typed_marker_absent_at(tr, leader).await? {
        return Err(CatalogError::Corrupt("未登记正文存在分页目录"));
    }
    materialization::require_no_orphan_at(tr, leader).await?;
    typed::require_no_state_at(tr, leader).await
}

impl ManagedCatalog {
    /// Complete bounded page and locator staging in one transaction. The
    /// marker remains absent until independent activation validation.
    pub(in crate::managed_catalog) async fn stage_typed_directory(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
        lane: &TypedPublicationLane<'_>,
    ) -> Result<()> {
        self.stage_typed_directory_inner(
            leader,
            route,
            epoch,
            reservation,
            lane,
            #[cfg(test)]
            || {},
        )
        .await
    }

    async fn stage_typed_directory_inner(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
        lane: &TypedPublicationLane<'_>,
        #[cfg(test)] before_apply: impl Fn(),
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let members = load_ordered_group(&tr, leader)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if members
            .iter()
            .any(|(proof, _)| !proof.admission.paged_visibility || proof.admission.route != route)
        {
            return Err(CatalogError::Invalid("分页目录需要原 v9 准入"));
        }
        if typed::published_outcomes_at(&tr, leader, &members)
            .await?
            .is_some()
        {
            return Ok(());
        }
        require_pending_typed_at(&tr, leader, &members, route, epoch, reservation).await?;
        lane.require_later_prefix_at(&tr).await?;
        lane.require_members(&members)?;
        drop(tr);
        for (_, debt) in &members {
            self.upload_attributes(leader.namespace, &NodeAttributes::from_file(&debt.file)?)
                .await?;
        }
        let original = &members;
        #[cfg(test)]
        let before_apply = &before_apply;
        self.db
            .run(|tr, _| async move {
                tr.set_option(foundationdb::options::TransactionOption::Timeout(4000))?;
                tr.set_option(foundationdb::options::TransactionOption::RetryLimit(3))?;
                let result = async {
                    let members = load_ordered_group(&tr, leader)
                        .await?
                        .ok_or(CatalogError::Incomplete)?;
                    require_same_group(original, &members)?;
                    if typed::published_outcomes_at(&tr, leader, &members)
                        .await?
                        .is_some()
                    {
                        return Ok(());
                    }
                    super::super::checkpoint::require_no_unregistered_checkpoint_at(&tr, leader)
                        .await?;
                    volume_write_binding::require_execution_at(
                        &tr,
                        leader.namespace,
                        leader.volume_id,
                        epoch,
                    )
                    .await?;
                    let plan = prepare_members_at(&tr, leader, &members, route, epoch, reservation)
                        .await?;
                    materialization::require_no_orphan_at(&tr, leader).await?;
                    if let Some(staged) = Plan::staged_at(&tr, leader).await? {
                        if staged.root != plan.root
                            || staged.pages.is_empty()
                            || staged.pages.len() > plan.pages.len()
                            || staged.pages != plan.pages[..staged.pages.len()]
                        {
                            return Err(CatalogError::Corrupt("分页目录原暂存前缀不同"));
                        }
                    }
                    let existing = typed::existing_at(&tr, leader, &members).await?;
                    if let Some(existing) = &existing {
                        existing.require_plan(&plan)?;
                    }
                    let locator_rows = if existing.is_none() {
                        typed::prepare_stage_at(&tr, leader, &members, &plan).await?
                    } else {
                        Vec::new()
                    };
                    // Database::run treats a wrapped domain result as a
                    // completed transaction. Finish all fallible checks
                    // before placing any writes in this transaction.
                    #[cfg(test)]
                    before_apply();
                    lane.require_later_prefix_at(&tr).await?;
                    lane.require_members(&members)?;
                    tr.set(&root_key(leader), &plan.root);
                    for (ordinal, page) in plan.pages.iter().enumerate() {
                        tr.set(&page_key(leader, ordinal), page);
                    }
                    for (key, value) in locator_rows {
                        tr.set(&key, &value);
                    }
                    Ok(())
                }
                .await;
                requests::retry_result(result)
            })
            .await??;
        Ok(())
    }

    /// Activate an exact staged group under the current writer. A committed
    /// marker replay authenticates the original result without republishing.
    pub(in crate::managed_catalog) async fn activate_typed_directory(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
        lane: &TypedPublicationLane<'_>,
    ) -> Result<Vec<PublishOutcome>> {
        self.db
            .run(|tr, _| async move {
                tr.set_option(foundationdb::options::TransactionOption::Timeout(4000))?;
                tr.set_option(foundationdb::options::TransactionOption::RetryLimit(3))?;
                let result = async {
                    let members = load_ordered_group(&tr, leader)
                        .await?
                        .ok_or(CatalogError::Incomplete)?;
                    if members
                        .iter()
                        .any(|(proof, _)| proof.admission.route != route)
                    {
                        return Err(CatalogError::OwnerFenced);
                    }
                    if let Some(outcomes) =
                        typed::published_outcomes_at(&tr, leader, &members).await?
                    {
                        return Ok(outcomes);
                    }
                    super::super::checkpoint::require_no_unregistered_checkpoint_at(&tr, leader)
                        .await?;
                    volume_write_binding::require_execution_at(
                        &tr,
                        leader.namespace,
                        leader.volume_id,
                        epoch,
                    )
                    .await?;
                    let plan = prepare_members_at(&tr, leader, &members, route, epoch, reservation)
                        .await?;
                    let references = typed::existing_at(&tr, leader, &members)
                        .await?
                        .ok_or(CatalogError::Incomplete)?;
                    references.require_plan(&plan)?;
                    let refs = members
                        .iter()
                        .map(|(proof, debt)| (proof, debt))
                        .collect::<Vec<_>>();
                    let marker = plan.marker(leader);
                    let frontier =
                        frontier::paged::prepare_publication_at(&tr, &refs, &marker).await?;
                    lane.require_later_prefix_at(&tr).await?;
                    lane.require_members(&members)?;
                    for (key, value) in frontier {
                        tr.set(&key, &value);
                    }
                    references.publish_at(&tr, leader);
                    tr.set(&marker_key(leader), &marker);
                    namespace_visibility::publish(&tr, leader.namespace);
                    Ok(members.iter().map(|_| PublishOutcome::Applied(1)).collect())
                }
                .await;
                requests::retry_result(result)
            })
            .await?
    }

    pub(crate) async fn publish_typed_deferred_group(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
        lane: &TypedPublicationLane<'_>,
    ) -> Result<Vec<PublishOutcome>> {
        self.stage_typed_directory(leader, route, epoch, reservation, lane)
            .await?;
        self.activate_typed_directory(leader, route, epoch, reservation, lane)
            .await
    }
}

#[cfg(test)]
impl ManagedCatalog {
    pub(in crate::managed_catalog) async fn fixture_stage_typed_before_apply(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
        lane: &TypedPublicationLane<'_>,
        before_apply: impl Fn(),
    ) -> Result<()> {
        self.stage_typed_directory_inner(leader, route, epoch, reservation, lane, before_apply)
            .await
    }

    pub(in crate::managed_catalog) async fn fixture_directory_stage_snapshot(
        &self,
        leader: &ActiveFileIntent,
    ) -> Result<Rows> {
        let tr = self.db.create_trx()?;
        let rows = read_page(
            &tr,
            &prefix(leader),
            None,
            super::super::super::MAX_PAGED_GROUP_FILES + 4,
            false,
        )
        .await?;
        if rows.next.is_some() {
            return Err(CatalogError::Incomplete);
        }
        Ok(rows.items)
    }

    pub(in crate::managed_catalog) async fn fixture_capture_typed_publication_lane<'a>(
        &self,
        leader: &ActiveFileIntent,
        device: &'a dyn ScsiTransport,
    ) -> Result<TypedPublicationLane<'a>> {
        let tr = self.db.create_trx()?;
        let members = load_ordered_group(&tr, leader)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let refs = members
            .iter()
            .map(|(proof, debt)| (proof, debt))
            .collect::<Vec<_>>();
        TypedPublicationLane::capture(device, ordered_source_proof(&refs)?)
    }

    pub(in crate::managed_catalog) fn fixture_directory_original_claim_keys(
        &self,
        original: &ActiveFileIntent,
    ) -> [Vec<u8>; 5] {
        [
            reservation_key(original),
            path_key(original),
            file_key(original),
            volume_key(original),
            super::super::super::record_key(original),
        ]
    }

    pub(in crate::managed_catalog) fn fixture_directory_overlay_marker_key(
        &self,
        leader: &ActiveFileIntent,
    ) -> Vec<u8> {
        marker_key(leader)
    }

    pub(in crate::managed_catalog) fn fixture_directory_overlay_page_key(
        &self,
        leader: &ActiveFileIntent,
        ordinal: usize,
    ) -> Vec<u8> {
        page_key(leader, ordinal)
    }

    pub(in crate::managed_catalog) async fn fixture_stage_directory_overlay(
        &self,
        leader: &ActiveFileIntent,
        count: usize,
        lose_reply: bool,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let members = load_ordered_group(&tr, leader)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let first = &members[0].0.admission;
        if !first.paged_visibility {
            return Err(CatalogError::Invalid("实验分页目录需要原 v9 准入"));
        }
        let route = first.route;
        let epoch = first.original.owner_epoch;
        let reservation = first.reservation;
        drop(tr);
        for (_, debt) in &members {
            self.upload_attributes(leader.namespace, &NodeAttributes::from_file(&debt.file)?)
                .await?;
        }
        // One immutable member page per transaction. Each iteration revalidates
        // the entire bounded original group; no physical command in retry.
        for ordinal in 0..count {
            self.db
                .run(|tr, _| async move {
                    tr.set_option(foundationdb::options::TransactionOption::Timeout(4000))?;
                    tr.set_option(foundationdb::options::TransactionOption::RetryLimit(3))?;
                    let result = async {
                        let plan = prepare_at(&tr, leader, route, epoch, reservation).await?;
                        if count > plan.pages.len() {
                            return Err(CatalogError::Invalid("实验分页目录页数超限"));
                        }
                        if tr.get(&marker_key(leader), false).await?.is_some() {
                            return Err(CatalogError::Incomplete);
                        }
                        let staged = Plan::staged_at(&tr, leader).await?;
                        let saved = if let Some(staged) = staged {
                            if staged.root != plan.root
                                || staged.pages.is_empty()
                                || staged.pages != plan.pages[..staged.pages.len()]
                                || staged.pages.len() < ordinal
                            {
                                return Err(CatalogError::Corrupt("实验分页目录原暂存前缀不同"));
                            }
                            staged.pages.len()
                        } else {
                            if ordinal != 0 {
                                return Err(CatalogError::Incomplete);
                            }
                            0
                        };
                        if saved == 0 {
                            tr.set(&root_key(leader), &plan.root);
                        }
                        if saved == ordinal {
                            tr.set(&page_key(leader, ordinal), &plan.pages[ordinal]);
                        }
                        Ok(())
                    }
                    .await;
                    requests::retry_result(result)
                })
                .await??;
        }
        if lose_reply {
            return Err(CatalogError::Client(foundationdb::FdbError::from_code(
                1021,
            )));
        }
        Ok(())
    }

    pub(in crate::managed_catalog) async fn fixture_activate_directory_overlay(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
        lose_reply: bool,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                tr.set_option(foundationdb::options::TransactionOption::Timeout(4000))?;
                tr.set_option(foundationdb::options::TransactionOption::RetryLimit(3))?;
                let result = async {
                    let plan = prepare_at(&tr, leader, route, epoch, reservation).await?;
                    let staged = Plan::staged_at(&tr, leader)
                        .await?
                        .ok_or(CatalogError::Incomplete)?;
                    if let Some(done) = materialization::completed_at(&tr, leader, &staged).await? {
                        if done.root != plan.root || done.pages != plan.pages {
                            return Err(CatalogError::Corrupt("实验分页目录原物化终态不同"));
                        }
                        return Ok(());
                    }
                    if staged.root != plan.root || staged.pages != plan.pages {
                        return Err(CatalogError::Incomplete);
                    }
                    let key = marker_key(leader);
                    let value = plan.marker(leader);
                    if let Some(saved) = tr.get(&key, false).await? {
                        if saved.as_ref() != value {
                            return Err(CatalogError::Corrupt("实验分页目录标记不同"));
                        }
                    } else {
                        materialization::require_no_orphan_at(&tr, leader).await?;
                        let members = load_ordered_group(&tr, leader)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        let references = typed::existing_at(&tr, leader, &members).await?;
                        if members[0].0.admission.paged_visibility {
                            let refs = members
                                .iter()
                                .map(|(proof, debt)| (proof, debt))
                                .collect::<Vec<_>>();
                            for (key, value) in
                                frontier::paged::prepare_publication_at(&tr, &refs, &value).await?
                            {
                                tr.set(&key, &value);
                            }
                        }
                        tr.set(&key, &value);
                        if let Some(references) = references {
                            references.publish_at(&tr, leader);
                        }
                        namespace_visibility::publish(&tr, leader.namespace);
                    }
                    Ok(())
                }
                .await;
                requests::retry_result(result)
            })
            .await??;
        if lose_reply {
            return Err(CatalogError::Client(foundationdb::FdbError::from_code(
                1021,
            )));
        }
        Ok(())
    }
}

/// Authenticated only after all original projected rows have been installed.
/// It refers to one exact RYW transaction, never another transaction at the
/// same numeric read version. Only the read-only fixture receives this token.
#[cfg(test)]
pub(in crate::managed_catalog) struct VerifiedReadGroup<'tx> {
    transaction: &'tx Transaction,
    route: ActiveLibraryRoute,
    members: Vec<(DurableBodyEvidence, IndexDebt)>,
    positions: std::collections::BTreeMap<(u64, Uuid), usize>,
}

#[cfg(test)]
impl<'tx> VerifiedReadGroup<'tx> {
    async fn verify(
        transaction: &'tx Transaction,
        members: Vec<(DurableBodyEvidence, IndexDebt)>,
    ) -> Result<Self> {
        let first = &members.first().ok_or(CatalogError::Incomplete)?.0.admission;
        let route = first.route;
        let namespace = first.original.namespace;
        let admissions = members
            .iter()
            .map(|(proof, _)| &proof.admission)
            .collect::<Vec<_>>();
        // This checks *all* original Q/path/file/volume claims as well as the
        // membership and exact physical ranges. It is stronger than the
        // generic per-member live-admission membership check.
        super::super::super::require_exact_group_at(transaction, &admissions).await?;
        let window = requests::window(transaction, namespace).await?;
        {
            use futures_util::{StreamExt, TryStreamExt, stream};
            stream::iter(members.iter())
                .map(|(proof, debt)| {
                    super::super::checkpoint::require_published_at(
                        transaction,
                        proof,
                        debt,
                        namespace,
                        Some(window),
                    )
                })
                .buffered(8)
                .try_for_each(|()| async { Ok(()) })
                .await?;
        }
        let positions: std::collections::BTreeMap<_, _> = members
            .iter()
            .enumerate()
            .map(|(ordinal, (proof, _))| {
                let original = &proof.admission.original;
                ((original.request_epoch, original.operation_id), ordinal)
            })
            .collect();
        if positions.len() != members.len() {
            return Err(CatalogError::Corrupt("实验分页目录原组成员身份重复"));
        }
        Ok(Self {
            transaction,
            route,
            members,
            positions,
        })
    }

    fn member(
        &self,
        transaction: &Transaction,
        route: ActiveLibraryRoute,
        request: &ActiveFileRequest,
    ) -> Result<&DurableBodyEvidence> {
        if !std::ptr::eq(self.transaction, transaction) || self.route != route {
            return Err(CatalogError::Corrupt("实验分页目录复用原组读版本不同"));
        }
        let ordinal = self
            .positions
            .get(&(request.request_epoch, request.operation_id))
            .ok_or(CatalogError::Corrupt("实验分页目录结果不属于原组"))?;
        let proof = &self.members[*ordinal].0;
        if proof.admission.original.request() != *request {
            return Err(CatalogError::Corrupt("实验分页目录请求与原组成员不同"));
        }
        Ok(proof)
    }

    pub(in crate::managed_catalog) fn require_request(
        &self,
        transaction: &Transaction,
        route: ActiveLibraryRoute,
        request: &ActiveFileRequest,
    ) -> Result<()> {
        self.member(transaction, route, request).map(|_| ())
    }

    pub(in crate::managed_catalog) fn require_member(
        &self,
        transaction: &Transaction,
        route: ActiveLibraryRoute,
        request: &ActiveFileRequest,
        receipt: &CommitReceipt,
    ) -> Result<()> {
        if self.member(transaction, route, request)?.receipt != *receipt {
            return Err(CatalogError::Corrupt("实验分页目录结果与原组成员不同"));
        }
        Ok(())
    }
}

/// Keep an exclusive borrow of the original transaction for the entire
/// read phase. Only read methods are exposed; no raw transaction or group
/// proof escapes, and the caller cannot mutate/reset it until this is dropped.
#[cfg(test)]
pub(in crate::managed_catalog) struct ProjectedRead<'tx> {
    transaction: &'tx Transaction,
    group: Option<VerifiedReadGroup<'tx>>,
}

#[cfg(test)]
impl ProjectedRead<'_> {
    async fn read<T>(&self, future: impl std::future::Future<Output = T>) -> T {
        if let Some(group) = &self.group {
            projected_read(self.transaction, &group.members, future).await
        } else {
            future.await
        }
    }

    pub(in crate::managed_catalog) async fn metadata(
        &self,
        namespace: Uuid,
        serial: &str,
        path: &[u8],
    ) -> Result<Option<ResolvedPath>> {
        self.read(ManagedCatalog::fixture_projected_metadata_at(
            self.transaction,
            namespace,
            serial,
            path,
        ))
        .await
    }

    pub(in crate::managed_catalog) async fn source(
        &self,
        namespace: Uuid,
        serial: &str,
        path: &[u8],
        fence: ReadCatalogFence<'_>,
    ) -> Result<Option<ActiveReadSource>> {
        self.read(ManagedCatalog::fixture_projected_source_at(
            self.transaction,
            namespace,
            serial,
            path,
            fence,
        ))
        .await
    }

    pub(in crate::managed_catalog) async fn result(
        &self,
        request: &ActiveFileRequest,
        route: ActiveLibraryRoute,
    ) -> Result<(Option<PublishOutcome>, bool)> {
        self.read(ManagedCatalog::original_result_at(
            self.transaction,
            request,
            route,
            self.group.as_ref(),
        ))
        .await
    }

    pub(in crate::managed_catalog) async fn children(
        &self,
        namespace: Uuid,
        root: &[u8],
    ) -> Result<Page<Child>> {
        let Some(ResolvedPath::Directory { id, .. }) = lookup::resolve_active_path_at_mode(
            self.transaction,
            namespace,
            lookup::path_components(root)?,
            false,
        )
        .await?
        else {
            return Err(CatalogError::Incomplete);
        };
        self.read(lookup::list_active_children_at(
            self.transaction,
            namespace,
            id,
            None,
            100,
        ))
        .await
    }
}

/// Only the isolated snapshot resolver calls this. Its transaction is never
/// committed. Both the marker and its entire immutable bounded page chain
/// are selected at that transaction's read version.
#[cfg(test)]
pub(in crate::managed_catalog) async fn project_at<'tx>(
    tr: &'tx mut Transaction,
    leader: &ActiveFileIntent,
) -> Result<ProjectedRead<'tx>> {
    let tr = &*tr;
    typed::require_untyped_at(tr, leader).await?;
    let Some(marker) = tr.get(&marker_key(leader), false).await? else {
        materialization::require_no_orphan_at(tr, leader).await?;
        return Ok(ProjectedRead {
            transaction: tr,
            group: None,
        });
    };
    let staged = Plan::staged_at(tr, leader)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let members = load_ordered_group(tr, leader)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if members
        .iter()
        .any(|(proof, _)| !proof.admission.paged_visibility)
    {
        return Err(CatalogError::Corrupt("实验分页目录原准入不同"));
    }
    let refs = members
        .iter()
        .map(|(proof, debt)| (proof, debt))
        .collect::<Vec<_>>();
    let pages = if let Some(done) = materialization::completed_at(tr, leader, &staged).await? {
        done.pages
    } else {
        staged.pages
    };
    let plan = Plan::build(leader, ordered_source_proof(&refs)?, pages)?;
    if plan.root != staged.root
        || marker.as_ref() != plan.marker(leader)
        || members.len() != plan.pages.len()
    {
        return Err(CatalogError::Corrupt("实验分页目录已发布标记或成员不同"));
    }
    let mut rows = Rows::new();
    for (ordinal, page) in plan.pages.iter().enumerate() {
        rows.extend(decode_page(leader, ordinal, page)?);
    }
    let mut keys = std::collections::HashSet::new();
    for (key, _) in &rows {
        if !keys.insert(key) || tr.get(key, false).await?.is_some() {
            return Err(CatalogError::Corrupt("实验分页目录原投影键冲突"));
        }
    }
    typed::require_no_locators_at(tr, leader, &members, &plan).await?;
    for (key, value) in &rows {
        tr.set(key, value);
    }
    let authority = ProjectionAuthority {
        transaction: std::ptr::from_ref(tr) as usize,
        members: members
            .iter()
            .map(|(proof, _)| proof.admission.original.clone())
            .collect(),
    };
    let group = PROJECTION
        .scope(authority, VerifiedReadGroup::verify(tr, members))
        .await?;
    Ok(ProjectedRead {
        transaction: tr,
        group: Some(group),
    })
}
