//! Typed discovery and immutable layout verification for a sealed group.
use super::*;
use crate::managed_catalog::target_reference::PagedTargetReference;

const DOMAIN: &[u8] = b"tape-rs/deferred-directory-typed-stage/1";
const LAYOUT_DOMAIN: &[u8] = b"tape-rs/deferred-directory-typed-layout-member/1";

fn layout_prefix(leader: &ActiveFileIntent) -> Vec<u8> {
    [prefix(leader).as_slice(), b"l"].concat()
}

fn layout_key(leader: &ActiveFileIntent, ordinal: usize) -> Vec<u8> {
    [
        layout_prefix(leader).as_slice(),
        &(ordinal as u16).to_be_bytes(),
    ]
    .concat()
}

fn layout_value(leader: &ActiveFileIntent, plan: &Plan, ordinal: usize) -> Vec<u8> {
    let payload = [
        Sha256::digest(&plan.root).as_slice(),
        Sha256::digest(&plan.pages[ordinal]).as_slice(),
    ]
    .concat();
    seal(LAYOUT_DOMAIN, &layout_key(leader, ordinal), &payload)
}

/// The original group remains visible through its typed locators. A sealed
/// prefix identifies exactly which members now have all four canonical layout
/// rows; no unsealed canonical row may take their place.
async fn layout_progress_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    plan: &Plan,
) -> Result<usize> {
    let rows = read_page(
        tr,
        &layout_prefix(leader),
        None,
        plan.pages.len() + 1,
        false,
    )
    .await?;
    if rows.next.is_some() || rows.items.len() > plan.pages.len() {
        return Err(CatalogError::Corrupt("分页原布局物化成员数不同"));
    }
    for (ordinal, (key, value)) in rows.items.iter().enumerate() {
        if *key != layout_key(leader, ordinal) || *value != layout_value(leader, plan, ordinal) {
            return Err(CatalogError::Corrupt("分页原布局物化封印不同"));
        }
    }
    Ok(rows.items.len())
}

fn state_key(leader: &ActiveFileIntent) -> Vec<u8> {
    [prefix(leader).as_slice(), b"t"].concat()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Staged,
    Published,
    Migrated,
}

fn state_value(leader: &ActiveFileIntent, root: &[u8], phase: Phase) -> Vec<u8> {
    let phase = match phase {
        Phase::Staged => 1,
        Phase::Published => 2,
        Phase::Migrated => 3,
    };
    seal(DOMAIN, &state_key(leader), &[&[phase], root].concat())
}

pub(super) struct References {
    plan: Plan,
    phase: Phase,
    layout_progress: usize,
    // Existing typed locators plus any exactly materialized layout rows.
    pub(super) rows: Vec<Rows>,
}

fn member_reference(
    leader: &ActiveFileIntent,
    plan: &Plan,
    ordinal: usize,
    proof: &DurableBodyEvidence,
    debt: &IndexDebt,
) -> Result<PagedTargetReference> {
    let source = DeferredBodySource::from_evidence(proof, debt)?;
    Ok(PagedTargetReference::for_member(
        leader,
        &proof.admission.original,
        &proof.receipt,
        ordinal,
        Sha256::digest(&plan.root).into(),
        source.proof,
    ))
}

fn expected_rows(
    leader: &ActiveFileIntent,
    members: &[(DurableBodyEvidence, IndexDebt)],
    plan: &Plan,
) -> Result<Vec<Rows>> {
    members
        .iter()
        .enumerate()
        .map(|(ordinal, (proof, debt))| {
            member_reference(leader, plan, ordinal, proof, debt)?.staged_rows(&proof.receipt.name)
        })
        .collect()
}

/// Projection into a discarded read transaction must never overlay actual
/// typed locators, even if the typed registration itself is missing.
#[cfg(test)]
pub(super) async fn require_no_locators_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    members: &[(DurableBodyEvidence, IndexDebt)],
    plan: &Plan,
) -> Result<()> {
    for (key, _) in expected_rows(leader, members, plan)?.into_iter().flatten() {
        if tr.get(&key, false).await?.is_some() {
            return Err(CatalogError::Incomplete);
        }
    }
    Ok(())
}

pub(super) async fn existing_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    members: &[(DurableBodyEvidence, IndexDebt)],
) -> Result<Option<References>> {
    let Some(raw) = tr.get(&state_key(leader), false).await? else {
        if !read_page(tr, &layout_prefix(leader), None, 1, false)
            .await?
            .items
            .is_empty()
        {
            return Err(CatalogError::Corrupt("分页原布局物化缺少定位登记"));
        }
        return Ok(None);
    };
    let staged = Plan::staged_at(tr, leader)
        .await?
        .ok_or(CatalogError::Corrupt("分页定位记录缺少原根"))?;
    let phase = if raw.as_ref() == state_value(leader, &staged.root, Phase::Staged) {
        Phase::Staged
    } else if raw.as_ref() == state_value(leader, &staged.root, Phase::Published) {
        Phase::Published
    } else {
        return Err(CatalogError::Corrupt("分页定位记录阶段不同"));
    };
    if staged.pages.len() != members.len() {
        return Err(CatalogError::Corrupt("分页定位记录缺少原成员页"));
    }
    let marker = tr.get(&marker_key(leader), false).await?;
    match (phase, marker.as_deref()) {
        (Phase::Staged, None) => {}
        (Phase::Published, Some(marker)) if marker == staged.marker(leader) => {}
        _ => return Err(CatalogError::Corrupt("分页定位记录与原可见标记不同")),
    }
    // Typed readers have no shadow materializer; any such rows are conflicting
    // evidence even after the marker.
    materialization::require_no_orphan_at(tr, leader).await?;
    let layout_progress = layout_progress_at(tr, leader, &staged).await?;
    if phase != Phase::Published && layout_progress != 0 {
        return Err(CatalogError::Corrupt("分页原布局物化缺少原可见标记"));
    }
    let mut rows = expected_rows(leader, members, &staged)?;
    for (ordinal, (proof, debt)) in members[..layout_progress].iter().enumerate() {
        let source = DeferredBodySource::from_evidence(proof, debt)?;
        rows[ordinal].extend(body_layouts::deferred_layout_rows(&source)?);
    }
    let peers = rows.iter().flatten().collect::<Vec<_>>();
    for batch in peers.chunks(8) {
        let mut pending = Vec::with_capacity(batch.len());
        for peer in batch {
            let (key, value) = *peer;
            pending.push(async move {
                if tr.get(key, false).await?.as_deref() != Some(value.as_slice()) {
                    return Err(CatalogError::Corrupt("分页原成员定位记录不同"));
                }
                Ok(())
            });
        }
        futures_util::future::try_join_all(pending).await?;
    }
    Ok(Some(References {
        plan: staged,
        phase,
        layout_progress,
        rows,
    }))
}

impl References {
    pub(super) fn require_plan(&self, plan: &Plan) -> Result<()> {
        if self.plan.root != plan.root || self.plan.pages != plan.pages {
            return Err(CatalogError::Corrupt("分页定位记录原根不同"));
        }
        Ok(())
    }

    pub(super) fn publish_at(&self, tr: &Transaction, leader: &ActiveFileIntent) {
        tr.set(
            &state_key(leader),
            &state_value(leader, &self.plan.root, Phase::Published),
        );
    }
}

/// Authenticate original marker replay at one read version. After physical
/// settlement use immutable original history instead of current path rows.
pub(super) async fn published_outcomes_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    members: &[(DurableBodyEvidence, IndexDebt)],
) -> Result<Option<Vec<PublishOutcome>>> {
    if tr.get(&marker_key(leader), false).await?.is_none() {
        return Ok(None);
    }
    let first = members.first().ok_or(CatalogError::Incomplete)?;
    let plan = Plan::staged_at(tr, leader)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if tr.get(&state_key(leader), false).await?.as_deref()
        == Some(state_value(leader, &plan.root, Phase::Migrated).as_slice())
    {
        let confirmed = confirmed_group_at(
            tr,
            &first.0.admission.original.request(),
            &first.0.receipt,
            None,
        )
        .await?
        .ok_or(CatalogError::Incomplete)?;
        require_same_group(members, &confirmed)?;
        require_historical_publications_at(tr, &confirmed).await?;
        for (proof, _) in members {
            let (key, expected) = proof.deferred_terminal(1);
            if tr.get(&key, false).await?.as_deref() != Some(expected.as_slice()) {
                return Err(CatalogError::Corrupt("分页原成功回执不同"));
            }
        }
        return Ok(Some(
            members
                .iter()
                .map(|_| PublishOutcome::AlreadyApplied(1))
                .collect(),
        ));
    }
    let reference = member_reference(leader, &plan, 0, &first.0, &first.1)?;
    let group = read_group_at(tr, reference).await?;
    if !group.published {
        return Err(CatalogError::Corrupt("分页原可见标记不同"));
    }
    Ok(Some(
        group
            .members
            .iter()
            .map(|_| PublishOutcome::AlreadyApplied(1))
            .collect(),
    ))
}

/// Stage only an unoccupied complete original locator set. Existing missing
/// or conflicting peers are never repaired or overwritten.
pub(super) async fn prepare_stage_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    members: &[(DurableBodyEvidence, IndexDebt)],
    plan: &Plan,
) -> Result<Rows> {
    let rows = expected_rows(leader, members, plan)?;
    let peers = rows.iter().flatten().collect::<Vec<_>>();
    for chunk in peers.chunks(8) {
        let mut pending = Vec::with_capacity(chunk.len());
        for (key, _) in chunk.iter().copied() {
            pending.push(async move {
                if tr.get(key, false).await?.is_some() {
                    return Err(CatalogError::Corrupt("分页目标定位记录已被占用"));
                }
                Ok(())
            });
        }
        futures_util::future::try_join_all(pending).await?;
    }
    let mut staged = rows.into_iter().flatten().collect::<Rows>();
    staged.push((
        state_key(leader),
        state_value(leader, &plan.root, Phase::Staged),
    ));
    Ok(staged)
}

pub(super) async fn require_no_state_at(tr: &Transaction, leader: &ActiveFileIntent) -> Result<()> {
    if tr.get(&state_key(leader), false).await?.is_some()
        || !read_page(tr, &layout_prefix(leader), None, 1, false)
            .await?
            .items
            .is_empty()
    {
        return Err(CatalogError::Incomplete);
    }
    Ok(())
}

#[cfg(test)]
pub(super) async fn require_untyped_at(tr: &Transaction, leader: &ActiveFileIntent) -> Result<()> {
    require_no_state_at(tr, leader).await
}

#[cfg(test)]
impl ManagedCatalog {
    /// Deliberate catalog corruption used by the public-source regression:
    /// make original canonical bytes visible without any physical settlement,
    /// remove the typed discovery records, and capture the previous exact rows
    /// so the isolated test can restore its original state afterward.
    pub(in crate::managed_catalog) async fn fixture_inject_unsettled_canonical_rows(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<Vec<(Vec<u8>, Option<Vec<u8>>)>> {
        let tr = self.db.create_trx()?;
        let plan = prepare_at(&tr, leader, route, epoch, reservation).await?;
        let members = load_ordered_group(&tr, leader)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let mut keys = std::collections::BTreeSet::from([state_key(leader)]);
        for (ordinal, page) in plan.pages.iter().enumerate() {
            keys.extend(
                decode_page(leader, ordinal, page)?
                    .into_iter()
                    .map(|(key, _)| key),
            );
        }
        keys.extend(
            expected_rows(leader, &members, &plan)?
                .into_iter()
                .flatten()
                .map(|(key, _)| key),
        );
        let mut saved = Vec::with_capacity(keys.len());
        for key in keys {
            let value = tr.get(&key, false).await?.map(|raw| raw.to_vec());
            saved.push((key, value));
        }
        checkpoint_migrate_at(
            &tr,
            leader,
            route,
            epoch,
            reservation,
            Sha256::digest(&plan.root).into(),
        )
        .await?;
        tr.clear(&state_key(leader));
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(saved)
    }

    pub(in crate::managed_catalog) fn fixture_directory_typed_layout_seal_key(
        &self,
        leader: &ActiveFileIntent,
        ordinal: usize,
    ) -> Vec<u8> {
        layout_key(leader, ordinal)
    }

    /// Install the exact canonical layout rows of one additional published
    /// member and its original seal in the same transaction. Directory edges,
    /// receipts, terminal and original reservations remain typed until their
    /// separate settlement/compatibility contract is available.
    pub(in crate::managed_catalog) async fn fixture_materialize_typed_layouts(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
        count: usize,
        lose_reply: bool,
    ) -> Result<()> {
        if count == 0 || count > super::super::super::super::MAX_PAGED_GROUP_FILES {
            return Err(CatalogError::Invalid("分页原布局物化成员数超限"));
        }
        for ordinal in 0..count {
            self.db
                .run(|tr, _| async move {
                    tr.set_option(foundationdb::options::TransactionOption::Timeout(4000))?;
                    tr.set_option(foundationdb::options::TransactionOption::RetryLimit(3))?;
                    let result = async {
                        // Reuse the full original publication validation, including
                        // current writer, exact claims and previously sealed rows.
                        let plan = prepare_at(&tr, leader, route, epoch, reservation).await?;
                        if count > plan.pages.len() {
                            return Err(CatalogError::Invalid("分页原布局物化成员数超限"));
                        }
                        let members = load_ordered_group(&tr, leader)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        let references = existing_at(&tr, leader, &members)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        references.require_plan(&plan)?;
                        if references.phase != Phase::Published {
                            return Err(CatalogError::Incomplete);
                        }
                        if ordinal < references.layout_progress {
                            return Ok(());
                        }
                        if ordinal != references.layout_progress {
                            return Err(CatalogError::Corrupt("分页原布局物化成员次序不同"));
                        }
                        let (proof, debt) = &members[ordinal];
                        let source = DeferredBodySource::from_evidence(proof, debt)?;
                        for (key, value) in body_layouts::deferred_layout_rows(&source)? {
                            tr.set(&key, &value);
                        }
                        tr.set(
                            &layout_key(leader, ordinal),
                            &layout_value(leader, &plan, ordinal),
                        );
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

    /// No live canonical rows; stage the bounded complete locator set in one
    /// transaction after all original member pages are durable.
    pub(in crate::managed_catalog) async fn fixture_stage_directory_references(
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
                    if staged.root != plan.root
                        || staged.pages != plan.pages
                        || tr.get(&marker_key(leader), false).await?.is_some()
                    {
                        return Err(CatalogError::Incomplete);
                    }
                    materialization::require_no_orphan_at(&tr, leader).await?;
                    let members = load_ordered_group(&tr, leader)
                        .await?
                        .ok_or(CatalogError::Incomplete)?;
                    if let Some(existing) = existing_at(&tr, leader, &members).await? {
                        existing.require_plan(&plan)?;
                        return Ok(());
                    }
                    let rows = expected_rows(leader, &members, &plan)?;
                    for member in &rows {
                        for (key, _) in member {
                            if tr.get(key, false).await?.is_some() {
                                return Err(CatalogError::Corrupt("分页目标定位记录已被占用"));
                            }
                        }
                    }
                    for member in rows {
                        for (key, value) in member {
                            tr.set(&key, &value);
                        }
                    }
                    tr.set(
                        &state_key(leader),
                        &state_value(leader, &plan.root, Phase::Staged),
                    );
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

/// One fully verified original group at one caller-owned read version.
/// No RYW writes or transaction cross-over are used by public discovery.
pub(in crate::managed_catalog) struct ReadGroup<'tx> {
    transaction: &'tx Transaction,
    published: bool,
    members: Vec<ReadMember>,
}

#[derive(Clone)]
pub(in crate::managed_catalog) struct ReadMember {
    pub(in crate::managed_catalog) reference: PagedTargetReference,
    request: ActiveFileRequest,
    pub(in crate::managed_catalog) receipt: CommitReceipt,
    pub(in crate::managed_catalog) metadata: ResolvedPath,
    pub(in crate::managed_catalog) binding: CopyLayoutBinding,
    pub(in crate::managed_catalog) layout: BodyLayout<'static>,
    pub(in crate::managed_catalog) layout_chunk: Vec<u8>,
    pub(in crate::managed_catalog) baseline: Option<crate::ltfs::recovery::IndexSourceIdentity>,
    source: ActiveIndexIdentity,
}

impl ReadMember {
    pub(in crate::managed_catalog) fn source_index(&self) -> ActiveIndexIdentity {
        self.source
    }

    pub(in crate::managed_catalog) fn matches_request(&self, request: &ActiveFileRequest) -> bool {
        self.request == *request
    }

    pub(in crate::managed_catalog) fn upload_receipt(
        &self,
        maximum: usize,
    ) -> Result<ActiveUploadReceipt> {
        let ResolvedPath::File {
            head,
            placement,
            attributes,
            ..
        } = &self.metadata
        else {
            return Err(CatalogError::Corrupt("分页成员不是文件"));
        };
        let attributes = attributes.clone().ok_or(CatalogError::Incomplete)?;
        let size = attributes.bytes().ok_or(CatalogError::Incomplete)?.len();
        if size > maximum {
            return Err(CatalogError::Invalid("原上传属性超过读取预算"));
        }
        Ok(ActiveUploadReceipt {
            receipt: self.receipt.clone(),
            version: head.version,
            barcode: placement.barcode.clone(),
            native_symlink: attributes.link_kind()? == link_kind::LinkKind::Native,
            attributes,
        })
    }
}

impl ReadGroup<'_> {
    pub(in crate::managed_catalog) fn member(
        &self,
        tr: &Transaction,
        reference: PagedTargetReference,
    ) -> Result<Option<&ReadMember>> {
        if !std::ptr::eq(tr, self.transaction) {
            return Err(CatalogError::Corrupt("分页定位记录复用原组读版本不同"));
        }
        let member = self
            .members
            .get(reference.ordinal())
            .ok_or(CatalogError::Corrupt("分页定位成员序号不同"))?;
        if member.reference != reference {
            return Err(CatalogError::Corrupt("分页定位记录与原成员不同"));
        }
        Ok(self.published.then_some(member))
    }
}

async fn verify_member_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    proof: &DurableBodyEvidence,
    debt: &IndexDebt,
    plan: &Plan,
    ordinal: usize,
    references: &Rows,
    layout_materialized: bool,
    window: RequestWindow,
) -> Result<ReadMember> {
    let original = &proof.admission.original;
    let source = DeferredBodySource::from_evidence(proof, debt)?;
    let receipt = &source.receipt;
    let ns = receipt.namespace;
    if receipt.expected_version.is_some()
        || receipt.size > MAX_UPLOAD_DIGEST_BYTES
        || s3_upload::parents::for_receipt(tr, receipt)
            .await?
            .is_some()
        || control::replicated_pools::archive::authorize_deferred_member(tr, original, true).await?
    {
        return Err(CatalogError::Corrupt("分页目录原成员不属于新文件实验"));
    }
    let copy = source.copy()?;
    let head = FileHead {
        version: copy.version,
        size: copy.size,
        copy_id: receipt.copy_id,
    };
    if !(window.first_retained..=window.accepting).contains(&receipt.request_epoch) {
        return Err(CatalogError::Corrupt("未结清分页原预约不在保留窗口内"));
    }
    let (saved, permit) = matching_at(tr, receipt)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if saved != *original
        || !parent_matches_at(tr, original).await?
        || !active_batch::target_matches_baseline(tr, receipt).await?
    {
        return Err(CatalogError::Corrupt("分页原目标条件或预约不同"));
    }
    // The original group check already authenticated all Q and target claims.
    // Readers must not require a current writer or recapture the barrier.
    if tr
        .get(&requests::intent_key(receipt), false)
        .await?
        .is_some()
        || tr.get(&upgraded_key(original), false).await?.is_some()
        || tr
            .get(&active_batch::claim_key(receipt), false)
            .await?
            .is_some()
    {
        return Err(CatalogError::Corrupt("分页原尝试进入其他发布状态"));
    }
    let (placement, baseline) = lookup::verify_deferred_body_baseline_at(tr, &source).await?;
    control::tape_import::require_app_pool_readable(tr, ns, placement.pool_id).await?;
    let attributes = NodeAttributes::from_file(&debt.file)?;
    if receipt.metadata_digest != Some(attributes.digest()) {
        return Err(CatalogError::Corrupt("分页原成员属性不同"));
    }
    attribute_objects::require_attributes(tr, ns, Some(&attributes)).await?;
    let binding = body_layouts::deferred_layout_at(
        tr,
        &source,
        if layout_materialized {
            body_layouts::DeferredLayoutAction::Require
        } else {
            body_layouts::DeferredLayoutAction::CheckStage
        },
    )
    .await?;
    let digests = body_layouts::load_deferred_digests_at(tr, &binding).await?;
    debt.require_digest_root(proof, &digests)?;
    let prepared =
        upload_receipts::prepare_at(tr, receipt, permit, &placement.barcode, &attributes, false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
    let mut rows = captured_member_rows(proof, &source, &attributes, prepared)?;
    rows.sort_by(|left, right| left.0.cmp(&right.0));
    if encode_page(leader, ordinal, &rows)? != plan.pages[ordinal] {
        return Err(CatalogError::Corrupt("分页成员原始目录页内容不同"));
    }
    let chunk_key = binding.layout_chunk_key(0);
    let mut layout_chunk = None;
    for (key, captured) in &rows {
        let expected = references
            .iter()
            .find(|(reference_key, _)| reference_key == key)
            .map(|(_, raw)| raw.as_slice());
        let actual = tr.get(key, false).await?;
        if actual.as_deref() != expected {
            return Err(CatalogError::Corrupt("分页成员原目录键冲突"));
        }
        if *key == chunk_key {
            layout_chunk = Some(if layout_materialized {
                actual.ok_or(CatalogError::Incomplete)?.to_vec()
            } else {
                captured.clone()
            });
        }
    }
    let (expected_binding, layout) = CopyLayoutBinding::from_deferred(&source)?;
    if expected_binding != binding {
        return Err(CatalogError::Corrupt("分页正文布局绑定不同"));
    }
    let layout_chunk = layout_chunk.ok_or(CatalogError::Incomplete)?;
    let object_metadata = object_metadata::read_at(tr, ns, receipt.metadata_digest).await?;
    Ok(ReadMember {
        binding,
        layout,
        layout_chunk,
        baseline,
        source: source.baseline,
        reference: member_reference(leader, plan, ordinal, proof, debt)?,
        request: original.request(),
        receipt: receipt.clone(),
        metadata: ResolvedPath::File {
            id: receipt.file_id,
            head,
            copy: Box::new(copy),
            placement,
            attributes: Some(attributes),
            object_metadata,
        },
    })
}

pub(in crate::managed_catalog) fn read_group_at(
    tr: &Transaction,
    reference: PagedTargetReference,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ReadGroup<'_>>> + Send + '_>> {
    Box::pin(read_group_inner(tr, reference))
}

async fn read_group_inner(
    tr: &Transaction,
    reference: PagedTargetReference,
) -> Result<ReadGroup<'_>> {
    let (ns, volume, epoch, operation) = reference.leader();
    let key = super::super::super::record_key_for_identity(
        ns,
        volume,
        epoch,
        operation,
        super::super::super::SUBTYPE,
    );
    let raw = tr.get(&key, false).await?.ok_or(CatalogError::Incomplete)?;
    let proof = DurableBodyEvidence::decode_for_key(ns, volume, epoch, operation, &raw)?;
    let leader = &proof.admission.original;
    // A syntactically supported locator is not a test activation. Old
    // unsupported-format fixtures remain unavailable without this record.
    if !proof.admission.paged_visibility || tr.get(&state_key(leader), false).await?.is_none() {
        return Err(CatalogError::Incomplete);
    }
    let members = load_ordered_group(tr, leader)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if members
        .iter()
        .any(|(proof, _)| !proof.admission.paged_visibility)
    {
        return Err(CatalogError::Corrupt("分页定位记录原准入不同"));
    }
    let references = existing_at(tr, leader, &members)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let refs = members
        .iter()
        .map(|(proof, debt)| (proof, debt))
        .collect::<Vec<_>>();
    let plan = Plan::build(
        leader,
        ordered_source_proof(&refs)?,
        references.plan.pages.clone(),
    )?;
    references.require_plan(&plan)?;
    let admissions = members
        .iter()
        .map(|(proof, _)| &proof.admission)
        .collect::<Vec<_>>();
    super::super::super::super::require_exact_group_at(tr, &admissions).await?;
    let window = requests::window(tr, ns).await?;
    let published = references.phase == Phase::Published;
    let mut verified = Vec::with_capacity(members.len());
    for (batch, chunk) in members.chunks(8).enumerate() {
        let mut pending = Vec::with_capacity(chunk.len());
        for (offset, (proof, debt)) in chunk.iter().enumerate() {
            let ordinal = batch * 8 + offset;
            pending.push(verify_member_at(
                tr,
                leader,
                proof,
                debt,
                &plan,
                ordinal,
                &references.rows[ordinal],
                ordinal < references.layout_progress,
                window,
            ));
        }
        verified.extend(futures_util::future::try_join_all(pending).await?);
    }
    let group = ReadGroup {
        transaction: tr,
        published,
        members: verified,
    };
    group.member(tr, reference)?;
    Ok(group)
}

pub(in crate::managed_catalog) fn read_member_at(
    tr: &Transaction,
    reference: PagedTargetReference,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<ReadMember>>> + Send + '_>> {
    Box::pin(async move {
        let group = read_group_at(tr, reference).await?;
        Ok(group.member(tr, reference)?.cloned())
    })
}

/// Discover the typed source at an already existing inode locator. Callers
/// distinguish an absent locator from an authenticated but unpublished one.
pub(in crate::managed_catalog) async fn file_reference_at(
    tr: &Transaction,
    namespace: Uuid,
    file: Uuid,
) -> Result<Option<PagedTargetReference>> {
    let key = active_batch::file_claim_key_for(namespace, file);
    let Some(raw) = tr.get(&key, true).await? else {
        return Ok(None);
    };
    match target_reference::TargetReference::file(&key, &raw)? {
        target_reference::TargetReference::Paged(reference) => Ok(Some(reference)),
        target_reference::TargetReference::S4(_) => Ok(None),
    }
}

/// Reopened reads authenticate the original selected locator and every peer;
/// no cached body layout is authority across FDB read versions.
pub(in crate::managed_catalog) async fn require_binding_at(
    tr: &Transaction,
    reference: PagedTargetReference,
    binding: &CopyLayoutBinding,
) -> Result<ReadMember> {
    let member = read_member_at(tr, reference)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if member.binding != *binding {
        return Err(CatalogError::Corrupt("分页正文读取原绑定不同"));
    }
    Ok(member)
}

/// Revalidate all immutable captured rows and exact current checkpoint
/// authority. This uses the same canonical encoder as the ordinary reader,
/// and never stages canonical rows before the physical settlement.
async fn checkpoint_plan_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: crate::scsi::reservation::ReservationKey,
) -> Result<(Plan, Vec<Rows>)> {
    let members = load_ordered_group(tr, leader)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let references = existing_at(tr, leader, &members)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if references.phase != Phase::Published {
        return Err(CatalogError::Incomplete);
    }
    let reference = member_reference(leader, &references.plan, 0, &members[0].0, &members[0].1)?;
    let group = read_group_at(tr, reference).await?;
    if group.member(tr, reference)?.is_none() {
        return Err(CatalogError::Incomplete);
    }
    for (ordinal, (proof, _)) in members.iter().enumerate() {
        let terminal = op_key(
            proof.receipt.namespace,
            proof.receipt.request_epoch,
            proof.receipt.operation_id,
        );
        let expected = references.rows[ordinal]
            .iter()
            .find(|(key, _)| *key == terminal)
            .map(|(_, value)| value.as_slice())
            .ok_or(CatalogError::Incomplete)?;
        proof
            .require_recovered_registration_with_terminal_at(
                tr,
                route,
                epoch,
                reservation,
                Some(expected),
            )
            .await?;
    }
    let typed_rows = expected_rows(leader, &members, &references.plan)?;
    Ok((references.plan, typed_rows))
}

/// Materialize the exact authenticated pages only inside the transaction
/// that also records the original physical history and retires reservations.
#[derive(PartialEq, Eq)]
pub(in crate::managed_catalog) struct PreparedCheckpointMigration {
    pub(in crate::managed_catalog) root: [u8; 32],
    clears: Vec<Vec<u8>>,
    writes: Rows,
}

impl PreparedCheckpointMigration {
    /// Detect cross-group canonical/locator overlap before any physical
    /// checkpoint or transaction write. Bound the exact encoded directory
    /// mutations, independently of the original body length.
    pub(in crate::managed_catalog) fn mutation_keys_and_bytes(
        &self,
        keys: &mut std::collections::HashSet<Vec<u8>>,
    ) -> Result<usize> {
        let mut bytes = 0usize;
        let mut original_keys = std::collections::HashSet::new();
        for (key, value_len) in self
            .clears
            .iter()
            .map(|key| (key, 0))
            .chain(self.writes.iter().map(|(key, value)| (key, value.len())))
        {
            // A typed locator may occupy the same key as its canonical
            // replacement. Only another original group's claim conflicts.
            original_keys.insert(key.clone());
            bytes = bytes
                .checked_add(key.len() + value_len + 64)
                .ok_or(CatalogError::Invalid("分页结清目录预算溢出"))?;
        }
        if original_keys.into_iter().any(|key| !keys.insert(key)) {
            return Err(CatalogError::Corrupt("分页结清目录跨组记录重叠"));
        }
        Ok(bytes)
    }

    pub(in crate::managed_catalog) fn apply(self, tr: &Transaction) {
        for key in self.clears {
            tr.clear(&key);
        }
        for (key, value) in self.writes {
            tr.set(&key, &value);
        }
    }
}

pub(in crate::managed_catalog) async fn prepare_checkpoint_migration_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: crate::scsi::reservation::ReservationKey,
) -> Result<PreparedCheckpointMigration> {
    let (plan, typed_rows) = checkpoint_plan_at(tr, leader, route, epoch, reservation).await?;
    let mut clears = Vec::new();
    let mut writes = Vec::new();
    for (ordinal, page) in plan.pages.iter().enumerate() {
        let rows = decode_page(leader, ordinal, page)?;
        clears.extend(typed_rows[ordinal].iter().map(|(key, _)| key.clone()));
        writes.extend(rows);
    }
    writes.push((
        state_key(leader),
        state_value(leader, &plan.root, Phase::Migrated),
    ));
    Ok(PreparedCheckpointMigration {
        root: Sha256::digest(&plan.root).into(),
        clears,
        writes,
    })
}

#[cfg(test)]
pub(in crate::managed_catalog) async fn checkpoint_migrate_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: crate::scsi::reservation::ReservationKey,
    root: [u8; 32],
) -> Result<()> {
    let prepared = prepare_checkpoint_migration_at(tr, leader, route, epoch, reservation).await?;
    if prepared.root != root {
        return Err(CatalogError::Corrupt("分页原结清目录根不同"));
    }
    prepared.apply(tr);
    Ok(())
}

/// Permanent historical directory root. Verify all retained immutable pages
/// and the exact migrated original marker, independent of current path state.
pub(in crate::managed_catalog) async fn checkpoint_history_root_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    source: [u8; 32],
) -> Result<[u8; 32]> {
    let staged = Plan::staged_at(tr, leader)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let plan = Plan::build(leader, source, staged.pages)?;
    if plan.root != staged.root
        || tr.get(&state_key(leader), false).await?.as_deref()
            != Some(state_value(leader, &plan.root, Phase::Migrated).as_slice())
        || tr.get(&marker_key(leader), false).await?.as_deref()
            != Some(plan.marker(leader).as_slice())
    {
        return Err(CatalogError::Corrupt("分页历史原结清目录不同"));
    }
    Ok(Sha256::digest(&plan.root).into())
}
