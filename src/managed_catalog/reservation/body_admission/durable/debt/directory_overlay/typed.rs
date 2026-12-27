//! Test-only typed discovery records for a complete staged directory group.
use super::*;
use crate::managed_catalog::target_reference::PagedTargetReference;

const DOMAIN: &[u8] = b"tape-rs/deferred-directory-typed-stage/1";

fn state_key(leader: &ActiveFileIntent) -> Vec<u8> {
    [prefix(leader).as_slice(), b"t"].concat()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Staged,
    Published,
}

fn state_value(leader: &ActiveFileIntent, root: &[u8], phase: Phase) -> Vec<u8> {
    let phase = match phase {
        Phase::Staged => 1,
        Phase::Published => 2,
    };
    seal(DOMAIN, &state_key(leader), &[&[phase], root].concat())
}

pub(super) struct References {
    plan: Plan,
    phase: Phase,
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

pub(super) async fn existing_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    members: &[(DurableBodyEvidence, IndexDebt)],
) -> Result<Option<References>> {
    let Some(raw) = tr.get(&state_key(leader), false).await? else {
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
    let rows = expected_rows(leader, members, &staged)?;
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

pub(super) async fn require_untyped_at(tr: &Transaction, leader: &ActiveFileIntent) -> Result<()> {
    if tr.get(&state_key(leader), false).await?.is_some() {
        return Err(CatalogError::Incomplete);
    }
    Ok(())
}

impl ManagedCatalog {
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
    let (placement, baseline) = lookup::fixture_verify_paged_body_source_at(tr, &source).await?;
    control::tape_import::require_app_pool_readable(tr, ns, placement.pool_id).await?;
    let attributes = NodeAttributes::from_file(&debt.file)?;
    if receipt.metadata_digest != Some(attributes.digest()) {
        return Err(CatalogError::Corrupt("分页原成员属性不同"));
    }
    attribute_objects::require_attributes(tr, ns, Some(&attributes)).await?;
    let binding = body_layouts::deferred_layout_at(
        tr,
        &source,
        body_layouts::DeferredLayoutAction::CheckStage,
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
    for (key, _) in &rows {
        let expected = references
            .iter()
            .find(|(reference_key, _)| reference_key == key)
            .map(|(_, raw)| raw.as_slice());
        if tr.get(key, false).await?.as_deref() != expected {
            return Err(CatalogError::Corrupt("分页成员原目录键冲突"));
        }
    }
    let (expected_binding, layout) = CopyLayoutBinding::from_deferred(&source)?;
    if expected_binding != binding {
        return Err(CatalogError::Corrupt("分页正文布局绑定不同"));
    }
    let chunk_key = binding.fixture_chunk_key(0);
    let layout_chunk = rows
        .into_iter()
        .find(|(key, _)| *key == chunk_key)
        .map(|(_, value)| value)
        .ok_or(CatalogError::Incomplete)?;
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
