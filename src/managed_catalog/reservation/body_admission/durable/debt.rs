//! Replayable directory mutation for one original file append.
//! This record describes directory changes, with no physical index generation
//! or location assigned to them until the actual checkpoint is written.
use super::*;
use crate::ltfs::index::{DirectoryNode, FileNode, LtfsIndex};

const SUBTYPE: u8 = 12;
const DOMAIN: &[u8] = b"tape-rs/deferred-index-debt/3";
const MAX_VALUE_BYTES: usize = 64 * 1024;
const MAX_GROUP_DEBT_BYTES: usize = 4 << 20;

pub(super) mod checkpoint_common;
pub(in crate::managed_catalog) mod directory_overlay;
pub(in crate::managed_catalog::reservation::body_admission) mod frontier;
pub(super) mod later_recovery;
mod paged_manifest;
pub(super) mod paged_registration;

const LEGACY_GROUP_MANIFEST: u8 = 1;
const REQUIRED_PAGES_GROUP_MANIFEST: u8 = 2;
const AUTHORITATIVE_GROUP_MANIFEST: u8 = 3;
pub(super) const FRONTIER_GROUP_MANIFEST: u8 = 4;
const PAGED_REGISTRATION_MANIFEST: u8 = 5;

/// Required pages deliberately use a new exact manifest version. A v1
/// executor cannot interpret this authority as an optional companion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeferredManifestFormat {
    Legacy,
    Companion,
    RequiredPages,
    AuthoritativePages,
    PagedRegistration,
    Frontier,
}

impl DeferredManifestFormat {
    fn version(self) -> u8 {
        match self {
            Self::Legacy | Self::Companion => LEGACY_GROUP_MANIFEST,
            Self::RequiredPages => REQUIRED_PAGES_GROUP_MANIFEST,
            Self::AuthoritativePages => AUTHORITATIVE_GROUP_MANIFEST,
            Self::PagedRegistration => PAGED_REGISTRATION_MANIFEST,
            Self::Frontier => FRONTIER_GROUP_MANIFEST,
        }
    }

    pub(crate) fn group_file_limit(self) -> usize {
        if matches!(self, Self::AuthoritativePages | Self::PagedRegistration) {
            super::super::MAX_PAGED_GROUP_FILES
        } else {
            super::super::MAX_DEFERRED_GROUP_FILES
        }
    }

    fn with_pages(self) -> bool {
        matches!(
            self,
            Self::Companion
                | Self::RequiredPages
                | Self::AuthoritativePages
                | Self::PagedRegistration
        )
    }
}

fn require_group_debt_budget(bytes: usize) -> Result<()> {
    if bytes > MAX_GROUP_DEBT_BYTES {
        return Err(CatalogError::Invalid("正文组欠账超出事务预算"));
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct IndexDebt {
    base_view: [u8; 32],
    pub(super) after_view: [u8; 32],
    digest_root: [u8; 32],
    digest_count: u32,
    pub(super) digest_pages: Vec<[u8; 32]>,
    before_uid: u64,
    after_uid: u64,
    // A replacement on this physical volume removes one file from the
    // directory. An overwrite placed on another volume is a new physical file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prior_file_uid: Option<u64>,
    // Complete directory metadata along the exact path, without children.
    parents: Vec<DirectoryNode>,
    pub(super) file: FileNode,
}

/// Recovery input for the exact original proof and replayed directory. Its
/// constructor is private to the verified deferred debt path.
pub(crate) struct DeferredBodyRecovery {
    physical_base: ActiveIndexIdentity,
    working: LtfsIndex,
    bodies: Vec<(Extent, [u8; 32])>,
    end_block: u64,
    source_proof: [u8; 32],
    after_view: [u8; 32],
}

impl DeferredBodyRecovery {
    pub(crate) fn into_parts(
        self,
    ) -> (
        ActiveIndexIdentity,
        LtfsIndex,
        Vec<(Extent, [u8; 32])>,
        u64,
        [u8; 32],
        [u8; 32],
    ) {
        (
            self.physical_base,
            self.working,
            self.bodies,
            self.end_block,
            self.source_proof,
            self.after_view,
        )
    }
    pub(crate) fn fingerprint_view(index: &LtfsIndex) -> crate::error::Result<[u8; 32]> {
        view_fingerprint(index).map_err(|error| crate::error::TapeError::Catalog(error.to_string()))
    }
}

/// Ordered immutable per-file proof/debt records share one physical
/// checkpoint. The original source identifiers remain independent for GET.
pub(super) fn ordered_source_proof(
    members: &[(&DurableBodyEvidence, &IndexDebt)],
) -> Result<[u8; 32]> {
    super::super::validate_ordered_group(
        &members
            .iter()
            .map(|(evidence, _)| &evidence.admission)
            .collect::<Vec<_>>(),
    )?;
    let mut prior = None;
    let mut group_hash = Sha256::new();
    group_hash.update(b"tape-rs/deferred-body-group/1");
    group_hash.update(members[0].0.admission.batch.as_bytes());
    let mut proof = [0; 32];
    for (evidence, debt) in members {
        if prior.is_some_and(|(view, uid)| view != debt.base_view || uid != debt.before_uid) {
            return Err(CatalogError::Invalid("延迟正文组目录欠账链不连续"));
        }
        proof = DeferredBodySource::from_evidence(evidence, debt)?.proof;
        group_hash.update(proof);
        prior = Some((debt.after_view, debt.after_uid));
    }
    if members.len() > 1 {
        proof = group_hash.finalize().into();
    }
    Ok(proof)
}

/// Validate the original physical membership and replay the directory changes
/// in append order. Every member remains bound to its own receipt and digest.
pub(super) fn recover_ordered_members(
    members: &[(&DurableBodyEvidence, &IndexDebt)],
    volume: &mut LtfsVolume<'_>,
) -> crate::error::Result<DeferredBodyRecovery> {
    ordered_source_proof(members)
        .map_err(|error| crate::error::TapeError::Catalog(error.to_string()))?;
    checkpoint_common::recover_members(members, volume)
}

impl DurableBodyEvidence {
    fn deferred_terminal(&self, version: u64) -> (Vec<u8>, Vec<u8>) {
        let receipt = &self.receipt;
        let op = op_key(
            receipt.namespace,
            receipt.request_epoch,
            receipt.operation_id,
        );
        let mut terminal = requests::terminal_value(&receipt_fingerprint(receipt), Some(version));
        terminal[0] = 2;
        terminal.extend_from_slice(&cancellation_fingerprint(&self.admission.original));
        (op, terminal)
    }
}

/// Build the same exact member page for experimental staging and public
/// read verification. Ordinary publication keeps its existing row writes.
fn captured_member_rows(
    evidence: &DurableBodyEvidence,
    source: &DeferredBodySource,
    attributes: &NodeAttributes,
    prepared: upload_receipts::Preparation,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let receipt = &source.receipt;
    let ns = receipt.namespace;
    let copy = source.copy()?;
    let head = FileHead {
        version: copy.version,
        size: copy.size,
        copy_id: receipt.copy_id,
    };
    let node = Node {
        kind: NodeKind::File,
        directory_version: None,
        parent: receipt.parent,
        name: receipt.name.clone(),
        attributes: Some(attributes.clone()),
    };
    let mut reverse_value = copy.version.to_be_bytes().to_vec();
    reverse_value.extend_from_slice(&receipt_fingerprint(receipt));
    let mut rows = body_layouts::deferred_layout_rows(source)?;
    rows.extend(prepared.captured_rows());
    rows.extend([
        (source.publication_key(), source.publication_value()?),
        (
            child_key(ns, receipt.parent, &receipt.name),
            receipt.file_id.as_bytes().to_vec(),
        ),
        (node_key(ns, receipt.file_id), encode_node(&node)),
        (head_key(ns, receipt.file_id), encode_head(&head)),
        (
            copy_key(ns, receipt.file_id, receipt.copy_id),
            copy_records::encode_physical_copy(&copy)?,
        ),
        (
            crate::managed_catalog::volume_key(
                receipt.volume_id,
                receipt.volume_scan_id,
                ns,
                receipt.file_id,
                receipt.copy_id,
            ),
            reverse_value,
        ),
        evidence.deferred_terminal(copy.version),
    ]);
    Ok(rows)
}
impl IndexDebt {
    #[cfg(test)]
    fn confirm(
        written: VerifiedBodyAppend<'_>,
        volume: &mut LtfsVolume<'_>,
        digests: &body_layouts::VerifiedDeferredDigests,
    ) -> crate::error::Result<(DurableBodyEvidence, Self)> {
        // Build and bound the exact replay record before issuing the physical
        // durability barrier. Any unrepresentable mutation retains the
        // original reservation and freezes further writes.
        let (admission, receipt) = written.parts();
        let draft = DurableBodyEvidence {
            admission: admission.clone(),
            receipt: receipt.clone(),
        };
        let debt = Self::capture(
            &draft,
            ActiveIndexIdentity::from(volume.committed_index_construct()),
            volume.index(),
            volume.staged_index(),
            digests,
        )
        .and_then(|debt| {
            debt.encode(&draft)?;
            Ok(debt)
        });
        let debt = match debt {
            Ok(debt) => debt,
            Err(error) => {
                let error = crate::error::TapeError::Catalog(error.to_string());
                volume.freeze_original_body_confirmation(&error);
                return Err(error);
            }
        };
        let evidence = DurableBodyEvidence::confirm(written, volume)?;
        Ok((evidence, debt))
    }

    pub(super) fn capture(
        evidence: &DurableBodyEvidence,
        verified: ActiveIndexIdentity,
        base: &LtfsIndex,
        staged: &LtfsIndex,
        digests: &body_layouts::VerifiedDeferredDigests,
    ) -> Result<Self> {
        let path = evidence.admission.original.ltfs_path()?;
        let file = staged
            .find_file(&path)
            .ok_or(CatalogError::Incomplete)?
            .clone();
        let mut parents = Vec::new();
        let mut directory = &staged.root;
        let (parent, _) = path.rsplit_once('/').ok_or(CatalogError::Incomplete)?;
        parents.push(directory_shell(directory));
        for name in parent.split('/').filter(|part| !part.is_empty()) {
            directory = directory
                .subdirs
                .iter()
                .find(|child| child.name == name)
                .ok_or(CatalogError::Incomplete)?;
            parents.push(directory_shell(directory));
        }
        if digests.size() != evidence.receipt.size
            || ContentDigest::Sha256(digests.whole()) != evidence.receipt.content_digest
        {
            return Err(CatalogError::Invalid("延迟正文分块摘要与原收据不同"));
        }
        let debt = Self {
            digest_root: digest_root(&evidence.receipt, digests.hashes())?,
            digest_count: evidence
                .receipt
                .size
                .div_ceil(body_layouts::RANGE_CHUNK_BYTES) as u32,
            digest_pages: body_layouts::deferred_digest_page_fingerprints(
                evidence.receipt.size,
                digests.hashes(),
            ),
            base_view: view_fingerprint(base)?,
            after_view: view_fingerprint(staged)?,
            before_uid: base.highest_file_uid,
            after_uid: staged.highest_file_uid,
            prior_file_uid: base.find_file(&path).map(|node| node.meta.file_uid),
            parents,
            file,
        };
        // The fingerprints above come from these exact immutable views.
        // Replay the directory mutation and compare the complete result; no
        // need to serialize the same two views again during fresh capture.
        debt.validate_base(evidence, verified, base)?;
        let replayed = debt.replay_delta(base)?;
        if replayed != *staged {
            return Err(CatalogError::Invalid("单文件索引欠账包含其他目录变化"));
        }
        Ok(debt)
    }

    pub(super) fn validate(&self, evidence: &DurableBodyEvidence) -> Result<()> {
        let intent = &evidence.admission.original;
        let path = intent.ltfs_path()?;
        let (parent, name) = path.rsplit_once('/').ok_or(CatalogError::Incomplete)?;
        let names = parent.split('/').filter(|part| !part.is_empty());
        if self.parents.len() != names.clone().count() + 1
            || !self
                .parents
                .iter()
                .skip(1)
                .map(|node| node.name.as_str())
                .eq(names)
            || self.parents.iter().any(|node| {
                node.delta_fields.is_some() || !node.files.is_empty() || !node.subdirs.is_empty()
            })
            || self.file.name != name
            || self.file.delta_fields.is_some()
            || self.file.symlink.is_some()
            || self.file.open_for_write == Some(true)
            || self.file.length != intent.expected_size
            || if intent.expected_size == 0 {
                !self.file.extents.is_empty()
            } else {
                self.file.extents.as_slice()
                    != [Extent {
                        partition: evidence.admission.partition,
                        start_block: evidence.admission.start_block,
                        byte_offset: 0,
                        byte_count: intent.expected_size,
                        file_offset: 0,
                    }]
            }
            || physical::prepare_file_node(&path, intent, &self.file)?.receipt != evidence.receipt
            || u64::from(self.digest_count)
                != intent
                    .expected_size
                    .div_ceil(body_layouts::RANGE_CHUNK_BYTES)
            || Some(self.digest_pages.len())
                != body_layouts::deferred_digest_page_count(intent.expected_size)
            || self.digest_pages.iter().any(|hash| *hash == [0; 32])
            || self.digest_root == [0; 32]
            || self.before_uid == 0
            || self.after_uid <= self.before_uid
            || self
                .prior_file_uid
                .is_some_and(|uid| uid == 0 || uid > self.before_uid)
        {
            return Err(CatalogError::Corrupt("索引欠账与原正文及元数据证明不符"));
        }
        Ok(())
    }

    /// Apply only to the verified logical view at the original UID watermark.
    /// The view retains its physical index identity. A new physical identity
    /// must come from the later actual LTFS checkpoint.
    fn replay(
        &self,
        evidence: &DurableBodyEvidence,
        verified: ActiveIndexIdentity,
        base: &LtfsIndex,
    ) -> Result<LtfsIndex> {
        self.validate_base(evidence, verified, base)?;
        if view_fingerprint(base)? != self.base_view {
            return Err(CatalogError::Invalid("索引欠账基线或 UID 水位不符"));
        }
        let view = self.replay_delta(base)?;
        if view_fingerprint(&view)? != self.after_view {
            return Err(CatalogError::Corrupt("索引欠账原恢复目录指纹不同"));
        }
        Ok(view)
    }

    fn validate_base(
        &self,
        evidence: &DurableBodyEvidence,
        verified: ActiveIndexIdentity,
        base: &LtfsIndex,
    ) -> Result<()> {
        self.validate(evidence)?;
        let original = &evidence.admission;
        if verified != original.index
            || base.incremental != verified.incremental
            || base.volume_uuid != original.index.volume_uuid
            || base.generation != original.index.generation
            || base.self_location != original.index.location
            || base.highest_file_uid != self.before_uid
            || directory_shell(&base.root) != self.parents[0]
        {
            return Err(CatalogError::Invalid("索引欠账基线或 UID 水位不符"));
        }
        Ok(())
    }

    // Both callers validate the base first. Fresh capture computes the two
    // fingerprints and compares the reconstruction to the exact staged view.
    // Persisted replay separately verifies both fingerprints.
    fn replay_delta(&self, base: &LtfsIndex) -> Result<LtfsIndex> {
        let mut view = base.clone();
        let mut directory = &mut view.root;
        let mut new_uids = Vec::new();
        for parent in self.parents.iter().skip(1) {
            if directory.files.iter().any(|file| file.name == parent.name) {
                return Err(CatalogError::Invalid("索引欠账父路径已被文件占用"));
            }
            let index = match directory
                .subdirs
                .iter()
                .position(|child| child.name == parent.name)
            {
                Some(index) => {
                    if directory_shell(&directory.subdirs[index]) != *parent {
                        return Err(CatalogError::Invalid("索引欠账父目录身份或属性改变"));
                    }
                    index
                }
                None => {
                    new_uids.push(parent.meta.file_uid);
                    directory.subdirs.push(parent.clone());
                    directory.subdirs.len() - 1
                }
            };
            directory = &mut directory.subdirs[index];
        }
        if directory
            .subdirs
            .iter()
            .any(|child| child.name == self.file.name)
        {
            return Err(CatalogError::Invalid("索引欠账目标路径已存在"));
        }
        let prior = directory
            .files
            .iter()
            .find(|file| file.name == self.file.name);
        if prior.map(|file| file.meta.file_uid) != self.prior_file_uid {
            return Err(CatalogError::Invalid("索引欠账原覆盖节点不同"));
        }
        if prior.is_some() {
            // The complete original base fingerprint protects the replaced
            // node and its old physical extents. LTFS allocates a fresh UID.
            directory.files.retain(|file| file.name != self.file.name);
        }
        new_uids.push(self.file.meta.file_uid);
        new_uids.sort_unstable();
        if self.after_uid - self.before_uid != new_uids.len() as u64
            || !new_uids
                .iter()
                .copied()
                .eq(self.before_uid + 1..=self.after_uid)
        {
            return Err(CatalogError::Corrupt("索引欠账新增 UID 不是原连续分配"));
        }
        directory.files.push(self.file.clone());
        view.highest_file_uid = self.after_uid;
        Ok(view)
    }

    pub(super) fn added_files(&self) -> u64 {
        u64::from(self.prior_file_uid.is_none())
    }

    #[cfg(test)]
    pub(super) fn recovery_input(
        &self,
        evidence: &DurableBodyEvidence,
        volume: &mut LtfsVolume<'_>,
    ) -> crate::error::Result<DeferredBodyRecovery> {
        recover_ordered_members(&[(evidence, self)], volume)
    }

    // Read the immutable pair at a single transaction read version. A caller
    // recovering a volume must still verify the actual physical baseline and
    // original range before replay or any further device operation.
    pub(super) async fn load_at(
        tr: &Transaction,
        intent: &ActiveFileIntent,
    ) -> Result<Option<(DurableBodyEvidence, Self)>> {
        let proof_key = super::key_for(intent);
        let debt_key = key_for(intent);
        let (proof, debt) =
            futures_util::try_join!(tr.get(&proof_key, false), tr.get(&debt_key, false),)?;
        match (proof, debt) {
            (None, None) => Ok(None),
            (Some(proof), Some(debt)) => {
                let proof = DurableBodyEvidence::decode(intent, &proof)?;
                let debt = Self::decode(&proof, &debt)?;
                Ok(Some((proof, debt)))
            }
            _ => Err(CatalogError::Corrupt("原索引欠账与正文证明缺少一方")),
        }
    }

    // Register the member proof and complete replayable directory mutation in
    // the same transaction. A partial pair cannot be repaired by inventing
    // missing metadata after the original device attempt.
    async fn store_at(
        &self,
        evidence: &DurableBodyEvidence,
        tr: &Transaction,
        digests: &[[u8; 32]],
    ) -> Result<bool> {
        evidence.require_registration_at(tr).await?;
        self.store_immutable_at(evidence, tr, digests).await
    }

    pub(super) async fn store_immutable_at(
        &self,
        evidence: &DurableBodyEvidence,
        tr: &Transaction,
        digests: &[[u8; 32]],
    ) -> Result<bool> {
        let key = key_for(&evidence.admission.original);
        let raw = self.encode(evidence)?;
        self.require_digest_root(evidence, digests)?;
        let existing =
            if let Some((proof, saved)) = Self::load_at(tr, &evidence.admission.original).await? {
                if saved != *self || proof.encode() != evidence.encode() {
                    return Err(CatalogError::Corrupt("原索引欠账或正文证明不可替换"));
                }
                true
            } else {
                false
            };
        let source = DeferredBodySource::from_evidence(evidence, self)?;
        let (binding, _) = body_layouts::CopyLayoutBinding::from_deferred(&source)?;
        let pages =
            body_layouts::prepare_deferred_digest_registration_at(tr, &binding, digests, existing)
                .await?;
        let inserted = evidence.store_immutable_at(tr).await?;
        if inserted {
            tr.set(&key, &raw);
            for (key, value) in pages {
                tr.set(&key, &value);
            }
        }
        Ok(inserted)
    }

    pub(super) fn require_digest_root(
        &self,
        evidence: &DurableBodyEvidence,
        digests: &[[u8; 32]],
    ) -> Result<()> {
        if self.digest_count as u64
            != evidence
                .receipt
                .size
                .div_ceil(body_layouts::RANGE_CHUNK_BYTES)
            || digest_root(&evidence.receipt, digests)? != self.digest_root
            || body_layouts::deferred_digest_page_fingerprints(evidence.receipt.size, digests)
                != self.digest_pages
        {
            return Err(CatalogError::Corrupt("延迟正文分块摘要与原证明欠账不同"));
        }
        Ok(())
    }

    /// Verify the exact terminal and original receipt without re-entering the
    /// full group lookup through upload_receipts::retained_at.
    pub(super) async fn require_receipt_at(
        &self,
        tr: &Transaction,
        evidence: &DurableBodyEvidence,
        version: u64,
        barcode: &str,
    ) -> Result<()> {
        let (op, terminal) = evidence.deferred_terminal(version);
        let attributes = NodeAttributes::from_file(&self.file)?;
        let len = attributes.bytes().ok_or(CatalogError::Incomplete)?.len();
        let manifest = AttributeManifest {
            digest: attributes.digest(),
            len: len as u32,
            chunks: len.div_ceil(CHUNK_SIZE) as u16,
        };
        let (saved, receipt) = tokio::join!(
            tr.get(&op, false),
            upload_receipts::require_at(tr, &evidence.receipt, barcode, manifest),
        );
        if saved?.as_deref() != Some(terminal.as_slice()) {
            return Err(CatalogError::Corrupt("延迟正文原请求成功回执不同"));
        }
        receipt
    }

    // Experimental single-member logical publication. The original Q and
    // volume-range claim remain held until a future checkpoint settles them;
    // no second append or ordinary S4 recovery is authorized by this method.
    // The caller must discard the entire transaction on any domain error.
    async fn publish_single_at<const CAPTURE: bool>(
        &self,
        evidence: &DurableBodyEvidence,
        tr: &Transaction,
        attributes: &NodeAttributes,
        takeover: Option<(
            ActiveLibraryRoute,
            u64,
            crate::scsi::reservation::ReservationKey,
        )>,
        capture: Option<&mut Vec<(Vec<u8>, Vec<u8>)>>,
        expected_references: Option<&[(Vec<u8>, Vec<u8>)]>,
    ) -> Result<PublishOutcome> {
        let source = DeferredBodySource::from_evidence(evidence, self)?;
        let (initial_binding, _) = body_layouts::CopyLayoutBinding::from_deferred(&source)?;
        let digests = body_layouts::load_deferred_digests_at(tr, &initial_binding).await?;
        self.require_digest_root(evidence, &digests)?;
        let receipt = &source.receipt;
        let intent = &evidence.admission.original;
        let namespace = receipt.namespace;
        if CAPTURE != evidence.admission.paged_visibility {
            return Err(CatalogError::Invalid("实验分页目录准入与发布方式不同"));
        }
        let copy = source.copy()?;
        let head = FileHead {
            version: copy.version,
            size: receipt.size,
            copy_id: receipt.copy_id,
        };
        let child = child_key(namespace, receipt.parent, &receipt.name);
        let node = node_key(namespace, receipt.file_id);
        let head_key = head_key(namespace, receipt.file_id);
        let copy_key = copy_key(namespace, receipt.file_id, receipt.copy_id);
        let reverse = crate::managed_catalog::volume_key(
            receipt.volume_id,
            receipt.volume_scan_id,
            namespace,
            receipt.file_id,
            receipt.copy_id,
        );
        let node_bytes = encode_node(&Node {
            kind: NodeKind::File,
            directory_version: None,
            parent: receipt.parent,
            name: receipt.name.clone(),
            attributes: Some(attributes.clone()),
        });
        let head_bytes = encode_head(&head);
        let copy_bytes = copy_records::encode_physical_copy(&copy)?;
        let mut reverse_bytes = copy.version.to_be_bytes().to_vec();
        reverse_bytes.extend_from_slice(&receipt_fingerprint(receipt));
        let logical_rows: [(&[u8], &[u8]); 5] = [
            (&child, receipt.file_id.as_bytes()),
            (&node, &node_bytes),
            (&head_key, &head_bytes),
            (&copy_key, &copy_bytes),
            (&reverse, &reverse_bytes),
        ];
        let placement = control::verified_placement(tr, receipt.volume_id)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if placement.namespace != namespace
            || placement.library_serial != receipt.library_serial
            || Some(placement.pool_id) != receipt.pool_id
            || attributes.digest() != receipt.metadata_digest.ok_or(CatalogError::Incomplete)?
        {
            return Err(CatalogError::Invalid("延迟正文发布要求原池及文件属性"));
        }
        let published = tr.get(&source.publication_key(), false).await?;
        let replica = control::replicated_pools::archive::authorize_deferred_member(
            tr,
            intent,
            published.is_some(),
        )
        .await?;
        if CAPTURE && replica {
            return Err(CatalogError::Invalid("实验分页目录不支持副本成员"));
        }
        if replica {
            control::tape_import::require_pool_readable(tr, namespace, placement.pool_id).await?;
        } else {
            control::tape_import::require_app_pool_readable(tr, namespace, placement.pool_id)
                .await?;
        }
        if let Some(published) = published {
            if published.as_ref() != source.publication_value()? {
                return Err(CatalogError::Corrupt("延迟正文原发布记录不同"));
            }
            if active_file_attempt_at(tr, &intent.request())
                .await?
                .is_some()
            {
                for (key, expected) in logical_rows {
                    if tr.get(key, false).await?.as_deref() != Some(expected) {
                        return Err(CatalogError::Corrupt("延迟正文原发布逻辑记录缺失或不同"));
                    }
                }
                body_layouts::deferred_layout_at(
                    tr,
                    &source,
                    body_layouts::DeferredLayoutAction::Require,
                )
                .await?;
            }
            self.require_receipt_at(tr, evidence, copy.version, &placement.barcode)
                .await?;
            return Ok(PublishOutcome::AlreadyApplied(copy.version));
        }
        let (op, terminal) = evidence.deferred_terminal(copy.version);
        // For a new publication this check also authorizes the exact original
        // replica member request. A receipt-backed replay above remains valid
        // after its parent archive has reached a terminal state.
        if control::reclaim::require_intent_in(
            tr,
            intent,
            control::reclaim::ReclaimProtocolContext::Single,
        )
        .await?
        .is_some()
        {
            return Err(CatalogError::Invalid("实验延迟正文发布不支持回收成员"));
        }
        if let Some((route, epoch, reservation)) = takeover {
            let expected_terminal = expected_references.and_then(|rows| {
                rows.iter()
                    .find(|(key, _)| *key == op)
                    .map(|(_, value)| value.as_slice())
            });
            evidence
                .require_recovered_registration_with_terminal_at(
                    tr,
                    route,
                    epoch,
                    reservation,
                    expected_terminal,
                )
                .await?;
        } else if evidence.store_at(tr).await? {
            return Err(CatalogError::Corrupt("延迟正文发布前缺少原持久化证明配对"));
        }
        let (saved, permit) = matching_at(tr, receipt)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if saved != *intent || !parent_matches_at(tr, intent).await? {
            return Err(CatalogError::Corrupt("延迟正文原预约或父目录不同"));
        }
        if !active_batch::target_matches_baseline(tr, receipt).await?
            || tr.get(&reverse, false).await?.is_some()
        {
            return Ok(PublishOutcome::OperationConflict);
        }
        for key in [
            active_batch::path_claim_key_for(namespace, receipt.parent, &receipt.name),
            active_batch::file_claim_key_for(namespace, receipt.file_id),
            op.clone(),
        ] {
            let saved = tr.get(&key, false).await?;
            let expected = expected_references.and_then(|rows| {
                rows.iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.as_slice())
            });
            if saved.as_deref() != expected {
                return Ok(PublishOutcome::OperationConflict);
            }
        }
        attribute_objects::require_attributes(tr, namespace, Some(attributes)).await?;
        let original_receipt =
            upload_receipts::prepare_at(tr, receipt, permit, &placement.barcode, attributes, false)
                .await?
                .ok_or(CatalogError::Incomplete)?;
        if CAPTURE {
            let rows = capture.ok_or(CatalogError::Incomplete)?;
            if published.is_some()
                || receipt.expected_version.is_some()
                || s3_upload::parents::for_receipt(tr, receipt)
                    .await?
                    .is_some()
                || receipt.size > MAX_UPLOAD_DIGEST_BYTES
            {
                return Err(CatalogError::Invalid(
                    "实验分页目录仅支持已有父目录的新文件",
                ));
            }
            body_layouts::deferred_layout_at(
                tr,
                &source,
                body_layouts::DeferredLayoutAction::CheckStage,
            )
            .await?;
            rows.extend(captured_member_rows(
                evidence,
                &source,
                attributes,
                original_receipt,
            )?);
            // The experiment does not overlay existing canonical rows.
            for (key, _) in rows.iter() {
                let expected = expected_references.and_then(|refs| {
                    refs.iter()
                        .find(|(k, _)| k == key)
                        .map(|(_, v)| v.as_slice())
                });
                if tr.get(key, false).await?.as_deref() != expected {
                    return Err(CatalogError::Invalid("实验分页目录要求原目标记录未物化"));
                }
            }
            return Ok(PublishOutcome::Applied(copy.version));
        }
        body_layouts::deferred_layout_at(tr, &source, body_layouts::DeferredLayoutAction::Stage)
            .await?;
        s3_upload::parents::publish_deferred_at(tr, receipt, &self.parents).await?;
        source.register_publication_at(tr).await?;
        original_receipt.apply(tr);
        for (key, value) in logical_rows {
            tr.set(key, value);
        }
        tr.set(&op, &terminal);
        namespace_visibility::publish(tr, namespace);
        Ok(PublishOutcome::Applied(copy.version))
    }

    pub(super) fn encode(&self, evidence: &DurableBodyEvidence) -> Result<Vec<u8>> {
        self.validate(evidence)?;
        let mut payload = vec![0; MAX_VALUE_BYTES - 33];
        let mut writer = std::io::Cursor::new(payload.as_mut_slice());
        serde_json::to_writer(&mut writer, self)
            .map_err(|_| CatalogError::Invalid("索引欠账无法编码或元数据超出单记录预算"))?;
        let len = writer.position() as usize;
        payload.truncate(len);
        let mut hash = Sha256::new();
        hash.update(DOMAIN);
        hash.update(key_for(&evidence.admission.original));
        hash.update(evidence.encode());
        hash.update(&payload);
        let mut value = hash.finalize().to_vec();
        value.push(if evidence.receipt.size > MAX_UPLOAD_DIGEST_BYTES {
            4
        } else {
            3
        });
        value.extend_from_slice(&payload);
        Ok(value)
    }

    fn decode(evidence: &DurableBodyEvidence, value: &[u8]) -> Result<Self> {
        let corrupt = || CatalogError::Corrupt("索引欠账记录无效");
        if !(34..=MAX_VALUE_BYTES).contains(&value.len())
            || value[32]
                != if evidence.receipt.size > MAX_UPLOAD_DIGEST_BYTES {
                    4
                } else {
                    3
                }
        {
            return Err(corrupt());
        }
        let debt: Self = serde_json::from_slice(&value[33..]).map_err(|_| corrupt())?;
        if debt.encode(evidence)? != value {
            return Err(corrupt());
        }
        Ok(debt)
    }
}

fn digest_root(receipt: &CommitReceipt, digests: &[[u8; 32]]) -> Result<[u8; 32]> {
    let ContentDigest::Sha256(whole) = receipt.content_digest else {
        return Err(CatalogError::Invalid("延迟正文要求整文件 SHA-256"));
    };
    if receipt.size > MAX_UPLOAD_DIGEST_BYTES {
        if Some(digests.len()) != body_layouts::deferred_digest_page_count(receipt.size) {
            return Err(CatalogError::Incomplete);
        }
        return Ok(Sha256::new()
            .chain_update(b"tape-rs/deferred-range-proof/2")
            .chain_update(receipt.size.to_be_bytes())
            .chain_update(whole)
            .chain_update(digests.as_flattened())
            .finalize()
            .into());
    }
    if digests.len() as u64 != receipt.size.div_ceil(body_layouts::RANGE_CHUNK_BYTES)
        || (receipt.size == 0 && whole != <[u8; 32]>::from(Sha256::digest([])))
        || (digests.len() == 1 && digests[0] != whole)
    {
        return Err(CatalogError::Invalid("延迟正文分块摘要长度或单块摘要不同"));
    }
    let mut hash = Sha256::new();
    hash.update(b"tape-rs/deferred-range-proof/1");
    hash.update(receipt.size.to_be_bytes());
    hash.update(whole);
    hash.update(digests.as_flattened());
    Ok(hash.finalize().into())
}

// Fingerprint the complete materialized logical base in a streaming fashion.
// This is distinct from the verified physical XML/construct SHA in the
// original admission. Neither can be substituted for the other.
#[cfg(test)]
thread_local! {
    static VIEW_FINGERPRINT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn view_fingerprint(index: &LtfsIndex) -> Result<[u8; 32]> {
    #[cfg(test)]
    VIEW_FINGERPRINT_CALLS.with(|calls| calls.set(calls.get() + 1));
    let loc =
        |location: crate::ltfs::index::IndexLocation| (location.partition, location.start_block);
    let mut hash = Sha256::new();
    hash.update(b"tape-rs/deferred-index-base-view/1");
    serde_json::to_writer(
        &mut hash,
        &(
            (
                index.incremental,
                index.materialized,
                index.previous_incremental_location.map(loc),
                &index.comment,
                &index.version,
                &index.creator,
                index.volume_uuid,
                index.generation,
                &index.update_time,
                loc(index.self_location),
                index.previous_location.map(loc),
            ),
            (
                index.allow_policy_update,
                index.highest_file_uid,
                &index.volume_lock_state,
                &index.unknown_elements,
                &index.root,
            ),
        ),
    )
    .map_err(|_| CatalogError::Invalid("索引欠账基线无法计算指纹"))?;
    Ok(hash.finalize().into())
}

fn directory_shell(node: &DirectoryNode) -> DirectoryNode {
    DirectoryNode {
        name: node.name.clone(),
        meta: node.meta.clone(),
        xattrs: node.xattrs.clone(),
        delta_fields: node.delta_fields.clone(),
        ..Default::default()
    }
}

fn key_for(intent: &ActiveFileIntent) -> Vec<u8> {
    super::record_key_for(intent, SUBTYPE)
}

pub(crate) struct PreparedDeferredMember {
    evidence: DurableBodyEvidence,
    debt: IndexDebt,
    digests: body_layouts::VerifiedDeferredDigests,
}

async fn require_segments_at(
    tr: &Transaction,
    admissions: &[&BodyAppendAdmission],
    members: &[PreparedDeferredMember],
) -> Result<()> {
    if let [admission] = admissions {
        if admission.original.expected_size > MAX_UPLOAD_DIGEST_BYTES {
            return segment_proof::require_large_terminal_at(
                tr,
                admission,
                members[0].digests.segment_seal,
            )
            .await;
        }
    }
    let proofs = segment_proof::load_seals_at(tr, admissions).await?;
    if members
        .iter()
        .zip(&proofs)
        .any(|(member, proof)| member.digests.segment_seal != proof.seal)
    {
        return Err(CatalogError::Corrupt("延迟正文分段证明与上传时不同"));
    }
    Ok(())
}

impl PreparedDeferredMember {
    /// Bound variable metadata before reserving any original range. JSON
    /// encoding of a byte digest takes at most 129 bytes, and the fixed
    /// framing allowance covers the new UID, timestamps, extents and hashes.
    pub(crate) fn require_budget(
        volume: &LtfsVolume<'_>,
        path: &str,
        metadata: Option<&crate::ltfs::volume::FileMetadata>,
        size: u64,
    ) -> crate::error::Result<()> {
        let invalid = || crate::error::TapeError::Refused {
            reason: "延迟正文成员欠账元数据超出写前预算".into(),
        };
        let (parent, name) = path.rsplit_once('/').ok_or_else(invalid)?;
        let mut bytes = 8192usize
            .saturating_add(name.len().saturating_mul(6))
            .saturating_add(
                body_layouts::deferred_digest_page_count(size)
                    .ok_or_else(invalid)?
                    .saturating_mul(130),
            );
        let mut directory = Some(&volume.index().root);
        for component in
            std::iter::once("").chain(parent.split('/').filter(|part| !part.is_empty()))
        {
            if !component.is_empty() {
                directory = directory
                    .and_then(|node| node.subdirs.iter().find(|child| child.name == component));
            }
            let shell_bytes = if let Some(node) = directory {
                serde_json::to_vec(&directory_shell(node))
                    .map_err(|_| invalid())?
                    .len()
            } else {
                // A newly created parent has default metadata, but its
                // escaped name may consume up to six bytes per input byte.
                2048usize.saturating_add(component.len().saturating_mul(6))
            };
            bytes = bytes.saturating_add(shell_bytes);
        }
        if let Some(metadata) = metadata {
            bytes = bytes.saturating_add(
                serde_json::to_vec(&(&metadata.meta, &metadata.xattrs))
                    .map_err(|_| invalid())?
                    .len(),
            );
        }
        if bytes > MAX_VALUE_BYTES {
            return Err(invalid());
        }
        Ok(())
    }

    pub(crate) fn capture(
        written: VerifiedBodyAppend<'_>,
        volume: &LtfsVolume<'_>,
        previous_view: &LtfsIndex,
        digests: body_layouts::VerifiedDeferredDigests,
    ) -> crate::error::Result<Self> {
        let (admission, receipt) = written.parts();
        admission.require_written(
            volume,
            &admission
                .original
                .ltfs_path()
                .map_err(|error| crate::error::TapeError::Catalog(error.to_string()))?,
            receipt,
        )?;
        let evidence = DurableBodyEvidence {
            admission: admission.clone(),
            receipt: receipt.clone(),
        };
        let debt = IndexDebt::capture(
            &evidence,
            volume.committed_index_construct().into(),
            previous_view,
            volume.staged_index(),
            &digests,
        )
        .map_err(|error| crate::error::TapeError::Catalog(error.to_string()))?;
        debt.encode(&evidence)
            .map_err(|error| crate::error::TapeError::Catalog(error.to_string()))?;
        Ok(Self {
            evidence,
            debt,
            digests,
        })
    }
}

pub(in crate::managed_catalog::reservation::body_admission) async fn member_evidence_exists(
    tr: &Transaction,
    intent: &ActiveFileIntent,
) -> Result<bool> {
    Ok(IndexDebt::load_at(tr, intent).await?.is_some())
}

const GROUP_SUBTYPE: u8 = 15;
const GROUP_DOMAIN: &[u8] = b"tape-rs/deferred-body-members/1";

pub(in crate::managed_catalog::reservation::body_admission) fn group_key(
    leader: &ActiveFileIntent,
) -> Vec<u8> {
    super::record_key_for(leader, GROUP_SUBTYPE)
}

pub(in crate::managed_catalog::reservation::body_admission) async fn group_manifest_exists(
    tr: &Transaction,
    leader: &ActiveFileIntent,
) -> Result<bool> {
    Ok(!read_page(tr, &group_key(leader), None, 1, false)
        .await?
        .items
        .is_empty())
}

pub(super) async fn require_unsealed_paged_group_at(
    tr: &Transaction,
    group: &[BodyAppendAdmission],
) -> Result<bool> {
    let first = group.first().ok_or(CatalogError::Incomplete)?;
    if !first.paged_group {
        return Ok(false);
    }
    paged_manifest::require_unsealed_prefix_at(tr, &group_key(&first.original), group).await
}

pub(super) fn encode_group_manifest(
    members: &[(&DurableBodyEvidence, &IndexDebt)],
    version: u8,
) -> Result<Vec<u8>> {
    let aggregate = ordered_source_proof(members)?;
    let leader = &members[0].0.admission.original;
    let mut payload = vec![version];
    payload.extend_from_slice(&(members.len() as u16).to_be_bytes());
    payload.extend_from_slice(&aggregate);
    for (evidence, debt) in members {
        let intent = &evidence.admission.original;
        payload.extend_from_slice(&intent.request_epoch.to_be_bytes());
        payload.extend_from_slice(intent.operation_id.as_bytes());
        payload.extend_from_slice(&DeferredBodySource::from_evidence(evidence, debt)?.proof);
    }
    let mut raw = Sha256::new()
        .chain_update(GROUP_DOMAIN)
        .chain_update(group_key(leader))
        .chain_update(&payload)
        .finalize()
        .to_vec();
    raw.extend_from_slice(&payload);
    Ok(raw)
}

fn build_group_manifest(
    members: &[(&DurableBodyEvidence, &IndexDebt)],
    format: DeferredManifestFormat,
) -> Result<(Vec<u8>, paged_manifest::Rows)> {
    let descriptors = members
        .iter()
        .map(|(evidence, debt)| Ok((&evidence.admission, debt.encode(evidence)?.len())))
        .collect::<Result<Vec<_>>>()?;
    let debt_bytes = descriptors.iter().try_fold(0usize, |total, (_, len)| {
        total
            .checked_add(*len)
            .ok_or(CatalogError::Invalid("正文组欠账预算溢出"))
    })?;
    require_group_debt_budget(debt_bytes)?;
    let key = group_key(
        &members
            .first()
            .ok_or(CatalogError::Incomplete)?
            .0
            .admission
            .original,
    );
    let manifest = encode_group_manifest(members, format.version())?;
    let pages = if format.with_pages() {
        paged_manifest::encode(&key, &manifest, &descriptors)?
    } else {
        Vec::new()
    };
    let manifest = if matches!(
        format,
        DeferredManifestFormat::AuthoritativePages | DeferredManifestFormat::PagedRegistration
    ) {
        paged_manifest::compact(&manifest, &pages)?
    } else {
        manifest
    };
    Ok((manifest, pages))
}

async fn store_group_manifest(
    tr: &Transaction,
    key: &[u8],
    manifest: &[u8],
    pages: &paged_manifest::Rows,
) -> Result<()> {
    // The original exact key and every companion key share this conflict
    // range. An orphaned page cannot be silently replaced during sealing.
    if !read_page(tr, key, None, 1, false).await?.items.is_empty() {
        return Err(CatalogError::Corrupt("原延迟正文组不可重复封存"));
    }
    tr.set(key, manifest);
    for (key, value) in pages {
        tr.set(key, value);
    }
    Ok(())
}

/// Count the physical directory and its still-outstanding original writes
/// at one read version. Durable debt authenticates the actual file delta;
/// unregistered reservations conservatively occupy one slot each.
pub(in crate::managed_catalog) async fn occupied_file_count_at(
    tr: &Transaction,
    namespace: Uuid,
    serial: &str,
    volume: Uuid,
) -> Result<u64> {
    let prefix = volume_prefix_for(namespace, volume);
    let (count, rows) = tokio::join!(
        active_volume::file_count_at(tr, serial, volume),
        read_page(tr, &prefix, None, MAX_PAGED_GROUP_FILES, false),
    );
    let count = count?;
    let rows = rows?;
    if let Some((key, raw)) = rows
        .items
        .iter()
        .find(|(key, raw)| key.len() == prefix.len() + 24 && raw.first() == Some(&9))
    {
        let admission = BodyAppendAdmission::decode(
            raw,
            namespace,
            read_u64(&key[prefix.len()..]),
            uuid_from(&key[prefix.len() + 8..])?,
        )?;
        return count
            .checked_add(Box::pin(frontier::paged::occupied_at(tr, &admission.original)).await?)
            .ok_or(CatalogError::Corrupt("分页正文占用数溢出"));
    }
    if let Some((_, raw)) = rows
        .items
        .iter()
        .find(|(key, raw)| key.len() == prefix.len() + 16 && raw.starts_with(b"SRD1"))
    {
        let pending = super::super::shared_records::DeferredSharedReservation::decode(raw)?;
        if frontier::paged::require_shared_membership_at(tr, &pending, true).await? {
            return count
                .checked_add(
                    Box::pin(frontier::paged::occupied_at(
                        tr,
                        pending.plan().members()[0].intent(),
                    ))
                    .await?,
                )
                .ok_or(CatalogError::Corrupt("分页正文占用数溢出"));
        }
    }
    if rows.next.is_some() {
        return Err(CatalogError::Corrupt("原正文占用超过范围预算"));
    }
    if rows.items.is_empty() {
        require_no_live_frontier_at(tr, namespace, volume).await?;
        return Ok(count);
    }
    let mut admissions = Vec::with_capacity(rows.items.len());
    let (_, index) = active_volume::observed_at(tr, serial, volume).await?;
    for (key, raw) in rows.items {
        if key.len() == prefix.len() + 16 && (raw.starts_with(b"SRD1") || raw.starts_with(b"SRR1"))
        {
            // This terminal shared group is not an ordinary occupancy proof.
            // Do not treat it as corrupt or infer capacity pressure from it.
            return Err(CatalogError::PoolBusy);
        }
        if key.len() != prefix.len() + 24 {
            return Err(CatalogError::Corrupt("原正文占用记录键无效"));
        }
        let epoch = read_u64(&key[prefix.len()..]);
        let operation = uuid_from(&key[prefix.len() + 8..])?;
        let admission = BodyAppendAdmission::decode(&raw, namespace, epoch, operation)?;
        if !admission.is_deferred() {
            // A legacy synchronous append may have advanced the physical
            // index without settling its original attempt yet.
            return Err(CatalogError::PoolBusy);
        }
        let intent = &admission.original;
        if intent.volume_id != volume
            || intent.library_serial != serial
            || admission.index != index
            || !claims_match(tr, intent).await?
            || matching_at(tr, &receipt_stub(intent))
                .await?
                .is_none_or(|(saved, _)| saved != *intent)
        {
            return Err(CatalogError::Corrupt("原正文占用预约不同"));
        }
        admissions.push(admission);
    }
    sort_volume_members(&mut admissions)?;
    validate_volume_groups(&admissions)?;
    let mut occupied = count;
    for group in admissions.chunk_by(|a, b| a.batch == b.batch) {
        let leader = &group[0];
        let added = if let Some(members) = load_ordered_group(tr, &leader.original).await? {
            let proofs = members
                .iter()
                .map(|(proof, _)| &proof.admission)
                .collect::<Vec<_>>();
            if !admission_group_matches(group, &proofs) {
                return Err(CatalogError::Corrupt("原正文占用成员不同"));
            }
            members
                .iter()
                .map(|(_, debt)| debt.added_files())
                .sum::<u64>()
        } else {
            if leader.is_grouped() {
                require_open_group_at(tr, &group.iter().collect::<Vec<_>>()).await?;
            } else {
                require_no_live_frontier_at(tr, namespace, volume).await?;
            }
            group.len() as u64
        };
        occupied = occupied
            .checked_add(added)
            .ok_or(CatalogError::Corrupt("原正文文件占用溢出"))?;
    }
    Ok(occupied)
}

/// The restricted continuation already re-read the original prefix, checked
/// every stored segment hash and proved the completed suffix with the same
/// original extent. Register immutable proof under current recovery authority.
pub(super) async fn register_recovered_range_at(
    tr: &Transaction,
    evidence: &DurableBodyEvidence,
    debt: &IndexDebt,
    digests: &body_layouts::VerifiedDeferredDigests,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: crate::scsi::reservation::ReservationKey,
) -> Result<()> {
    let admission = &evidence.admission;
    require_exact_group_at(tr, &[admission]).await?;
    evidence
        .require_recovered_registration_at(tr, route, epoch, reservation)
        .await?;
    let proofs = segment_proof::load_seals_at(tr, &[admission]).await?;
    if proofs[0].seal != digests.segment_seal
        || !admission.frontier_group
        || group_manifest_exists(tr, &admission.original).await?
        || member_evidence_exists(tr, &admission.original).await?
    {
        return Err(CatalogError::Corrupt("续传原正文证明不同"));
    }
    let refs = [(evidence, debt)];
    frontier::require_new_at(tr, &refs).await?;
    let manifest = encode_group_manifest(&refs, FRONTIER_GROUP_MANIFEST)?;
    debt.store_immutable_at(evidence, tr, digests.hashes())
        .await?;
    tr.set(&group_key(&admission.original), &manifest);
    frontier::register_at(tr, &refs).await?;
    segment_proof::clear_at(tr, &admission.original);
    Ok(())
}

pub(super) async fn load_ordered_group(
    tr: &Transaction,
    leader: &ActiveFileIntent,
) -> Result<Option<Vec<(DurableBodyEvidence, IndexDebt)>>> {
    Ok(load_ordered_group_with_frontier(tr, leader)
        .await?
        .map(|(members, _)| members))
}

/// Load both group membership and verified frontier authority at one read version.
pub(super) async fn load_ordered_group_with_frontier(
    tr: &Transaction,
    leader: &ActiveFileIntent,
) -> Result<Option<(Vec<(DurableBodyEvidence, IndexDebt)>, bool)>> {
    load_original_group_manifest_at::<true>(tr, leader).await
}

/// Decode the original immutable member manifest. The caller must also check
/// its live or historical frontier context before using it as authority.
async fn load_original_group_manifest_at<const CHECK_FRONTIER: bool>(
    tr: &Transaction,
    leader: &ActiveFileIntent,
) -> Result<Option<(Vec<(DurableBodyEvidence, IndexDebt)>, bool)>> {
    #[cfg(test)]
    directory_overlay::count_group_load();
    let key = group_key(leader);
    let Some((mut manifest, pages)) = paged_manifest::read_group_at(tr, &key).await? else {
        let member = IndexDebt::load_at(tr, leader).await?;
        if member
            .as_ref()
            .is_some_and(|(proof, _)| proof.admission.is_grouped())
        {
            return Err(CatalogError::Corrupt("原延迟正文组缺少不可变成员清单"));
        }
        return Ok(member.map(|member| (vec![member], false)));
    };
    let corrupt = || CatalogError::Corrupt("原延迟正文组清单无效");
    if manifest.len() < 67 {
        return Err(corrupt());
    }
    let version = manifest[32];
    match version {
        LEGACY_GROUP_MANIFEST => {}
        FRONTIER_GROUP_MANIFEST if pages.is_empty() => {}
        REQUIRED_PAGES_GROUP_MANIFEST if !pages.is_empty() => {}
        AUTHORITATIVE_GROUP_MANIFEST => {
            manifest = paged_manifest::expand(&key, &manifest, &pages)?;
        }
        PAGED_REGISTRATION_MANIFEST => {
            paged_registration::require_sealed_barrier_at(tr, leader, &manifest).await?;
            manifest = paged_manifest::expand(&key, &manifest, &pages)?;
        }
        _ => return Err(corrupt()),
    }
    let count =
        u16::from_be_bytes(manifest[33..35].try_into().expect("fixed group header")) as usize;
    if count == 0
        || count
            > if matches!(
                version,
                AUTHORITATIVE_GROUP_MANIFEST | PAGED_REGISTRATION_MANIFEST
            ) {
                super::super::MAX_PAGED_GROUP_FILES
            } else {
                super::super::MAX_DEFERRED_GROUP_FILES
            }
        || manifest.len() != 67 + 56 * count
    {
        return Err(corrupt());
    }
    let digest: [u8; 32] = Sha256::new()
        .chain_update(GROUP_DOMAIN)
        .chain_update(&key)
        .chain_update(&manifest[32..])
        .finalize()
        .into();
    if manifest[..32] != digest {
        return Err(corrupt());
    }
    let mut group = Vec::with_capacity(count);
    let mut debt_lengths = Vec::with_capacity(count);
    for member in manifest[67..].chunks_exact(56) {
        let epoch = read_u64(member);
        let operation = uuid_from(&member[8..24])?;
        let proof_key = super::record_key_for_identity(
            leader.namespace,
            leader.volume_id,
            epoch,
            operation,
            super::SUBTYPE,
        );
        let debt_key = super::record_key_for_identity(
            leader.namespace,
            leader.volume_id,
            epoch,
            operation,
            SUBTYPE,
        );
        let (proof, debt) =
            futures_util::try_join!(tr.get(&proof_key, false), tr.get(&debt_key, false))?;
        let proof = DurableBodyEvidence::decode_for_key(
            leader.namespace,
            leader.volume_id,
            epoch,
            operation,
            &proof.ok_or(CatalogError::Incomplete)?,
        )?;
        let debt_raw = debt.ok_or(CatalogError::Incomplete)?;
        let debt = IndexDebt::decode(&proof, &debt_raw)?;
        debt_lengths.push(debt_raw.len());
        if DeferredBodySource::from_evidence(&proof, &debt)?
            .proof
            .as_slice()
            != &member[24..56]
        {
            return Err(corrupt());
        }
        group.push((proof, debt));
    }
    let refs = group
        .iter()
        .map(|(evidence, debt)| (evidence, debt))
        .collect::<Vec<_>>();
    if group[0].0.admission.paged_registration != (version == PAGED_REGISTRATION_MANIFEST) {
        return Err(corrupt());
    }
    if !group[0].0.admission.is_grouped()
        || group[0].0.admission.paged_group
            != matches!(
                version,
                AUTHORITATIVE_GROUP_MANIFEST | PAGED_REGISTRATION_MANIFEST
            )
        || group[0].0.admission.original != *leader
        || encode_group_manifest(&refs, version)?.as_slice() != manifest.as_slice()
    {
        return Err(corrupt());
    }
    if !pages.is_empty() {
        let descriptors = group
            .iter()
            .zip(debt_lengths)
            .map(|((evidence, _), len)| (&evidence.admission, len))
            .collect::<Vec<_>>();
        if paged_manifest::encode(&key, &manifest, &descriptors)? != pages {
            return Err(CatalogError::Corrupt("分页正文组封存根或成员页不同"));
        }
    }
    if group[0].0.admission.frontier_group && version != FRONTIER_GROUP_MANIFEST {
        return Err(corrupt());
    }
    if CHECK_FRONTIER && version == FRONTIER_GROUP_MANIFEST {
        frontier::require_at(tr, &refs).await?;
    }
    Ok(Some((group, version == FRONTIER_GROUP_MANIFEST)))
}

pub(super) async fn frontier_leaders_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
) -> Result<Vec<ActiveFileIntent>> {
    frontier::leaders_at(tr, leader).await
}

pub(in crate::managed_catalog::reservation::body_admission) async fn require_frontier_append_at(
    tr: &Transaction,
    prior: &[&BodyAppendAdmission],
    next: &BodyAppendAdmission,
) -> Result<()> {
    frontier::require_append_at(tr, prior, next).await
}

/// Proof of the exact published frontier, bound to the original writer.
#[derive(PartialEq, Eq)]
pub(crate) struct PublishedDeferredGroup {
    leader: ActiveFileIntent,
    base: crate::ltfs::volume::CommittedIndexConstruct,
    end: u64,
    files: usize,
    bytes: u64,
    source: [u8; 32],
    after: [u8; 32],
    paged: bool,
    group_count: u64,
    reservation: crate::scsi::reservation::ReservationKey,
}
impl PublishedDeferredGroup {
    pub(crate) fn is_paged(&self) -> bool {
        self.paged
    }
    pub(crate) fn group_count(&self) -> u64 {
        self.group_count
    }
    pub(crate) fn base(&self) -> crate::ltfs::volume::CommittedIndexConstruct {
        self.base
    }
    pub(crate) fn body_end(&self) -> u64 {
        self.end
    }
    pub(crate) fn files(&self) -> usize {
        self.files
    }
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }
    pub(crate) fn source_proof(&self) -> [u8; 32] {
        self.source
    }
    pub(crate) fn after_view(&self) -> [u8; 32] {
        self.after
    }
    pub(crate) fn reservation(&self) -> crate::scsi::reservation::ReservationKey {
        self.reservation
    }
}

/// Immutable ordinary prefix of the isolated two-kind frontier. The exact
/// singleton original live value is reconstructed from published member
/// proofs and the original history; the caller verifies the actual mixed
/// envelope and complete admission/claim union separately.
pub(in crate::managed_catalog::reservation::body_admission) struct MixedOrdinary {
    pub(crate) published: PublishedDeferredGroup,
    pub(crate) admissions: Vec<BodyAppendAdmission>,
    pub(crate) original_live: Vec<u8>,
    pub(crate) receipts: Vec<CommitReceipt>,
}

impl PublishedDeferredGroup {
    pub(in crate::managed_catalog::reservation::body_admission) fn leader(
        &self,
    ) -> &ActiveFileIntent {
        &self.leader
    }
}

impl MixedOrdinary {
    /// Replay the original ordinary debt and recover its exclusive record
    /// spans without interpreting the separately packed shared tail.
    pub(in crate::managed_catalog::reservation::body_admission) async fn recovery_prefix_at(
        &self,
        tr: &Transaction,
        volume: &mut LtfsVolume<'_>,
    ) -> crate::error::Result<DeferredBodyRecovery> {
        let tape = |e: CatalogError| crate::error::TapeError::Catalog(e.to_string());
        let Some((members, true)) =
            load_original_group_manifest_at::<false>(tr, self.published.leader())
                .await
                .map_err(tape)?
        else {
            return Err(tape(CatalogError::Incomplete));
        };
        let refs = members
            .iter()
            .map(|(proof, debt)| (proof, debt))
            .collect::<Vec<_>>();
        if members.len() != self.admissions.len()
            || members
                .iter()
                .zip(&self.admissions)
                .zip(&self.receipts)
                .any(|(((proof, _), admission), receipt)| {
                    proof.admission.encode() != admission.encode() || &proof.receipt != receipt
                })
            || ordered_source_proof(&refs).map_err(tape)? != self.published.source_proof()
        {
            return Err(tape(CatalogError::Corrupt("混合普通原恢复前沿不同")));
        }
        checkpoint_common::recover_members(&refs, volume)
    }

    pub(in crate::managed_catalog::reservation::body_admission) async fn load_at(
        tr: &Transaction,
        leader: &ActiveFileIntent,
        shared_files: usize,
        shared_bytes: u64,
        shared_debt_bytes: usize,
        write: bool,
    ) -> Result<Self> {
        Self::load_mode(
            tr,
            leader,
            shared_files,
            shared_bytes,
            shared_debt_bytes,
            write,
            false,
        )
        .await
    }

    pub(in crate::managed_catalog::reservation::body_admission) async fn historical_at(
        tr: &Transaction,
        namespace: Uuid,
        volume: Uuid,
        epoch: u64,
        operation: Uuid,
        shared_files: usize,
        shared_bytes: u64,
        shared_debt_bytes: usize,
    ) -> Result<Self> {
        let key =
            super::record_key_for_identity(namespace, volume, epoch, operation, super::SUBTYPE);
        let raw = tr.get(&key, false).await?.ok_or(CatalogError::Incomplete)?;
        let proof = DurableBodyEvidence::decode_for_key(namespace, volume, epoch, operation, &raw)?;
        Self::load_mode(
            tr,
            &proof.admission.original,
            shared_files,
            shared_bytes,
            shared_debt_bytes,
            false,
            true,
        )
        .await
    }

    pub(in crate::managed_catalog::reservation::body_admission) async fn bodies_at(
        &self,
        tr: &Transaction,
    ) -> Result<Vec<(Extent, [u8; 32])>> {
        let Some((members, true)) =
            load_original_group_manifest_at::<false>(tr, self.published.leader()).await?
        else {
            return Err(CatalogError::Incomplete);
        };
        if members.len() != self.admissions.len()
            || members
                .iter()
                .zip(&self.admissions)
                .zip(&self.receipts)
                .any(|(((proof, _), admission), receipt)| {
                    proof.admission.encode() != admission.encode() || &proof.receipt != receipt
                })
        {
            return Err(CatalogError::Corrupt("混合普通原恢复前沿不同"));
        }
        let refs = members
            .iter()
            .map(|(proof, debt)| (proof, debt))
            .collect::<Vec<_>>();
        if ordered_source_proof(&refs)? != self.published.source_proof() {
            return Err(CatalogError::Corrupt("混合普通原恢复证明不同"));
        }
        let mut bodies = Vec::new();
        for (proof, debt) in members {
            let ContentDigest::Sha256(hash) = proof.receipt.content_digest else {
                return Err(CatalogError::Incomplete);
            };
            if let Some(extent) = debt.file.extents.first() {
                bodies.push((extent.clone(), hash));
            }
        }
        Ok(bodies)
    }

    async fn load_mode(
        tr: &Transaction,
        leader: &ActiveFileIntent,
        shared_files: usize,
        shared_bytes: u64,
        shared_debt_bytes: usize,
        write: bool,
        historical: bool,
    ) -> Result<Self> {
        let Some((members, true)) = load_original_group_manifest_at::<false>(tr, leader).await?
        else {
            return Err(CatalogError::Incomplete);
        };
        let first = &members[0].0.admission;
        if !first.frontier_group
            || first.original != *leader
            || members.iter().any(|(proof, debt)| {
                let admission = &proof.admission;
                admission.batch != first.batch
                    || admission.paged_group
                    || admission.original.expected_version.is_some()
                    || debt.added_files() != 1
                    || debt.after_uid.checked_sub(debt.before_uid) != Some(1)
            })
            || tr
                .get(&super::record_key_for(leader, 13), false)
                .await?
                .is_some()
        {
            return Err(CatalogError::PoolBusy);
        }
        let refs = members
            .iter()
            .map(|(proof, debt)| (proof, debt))
            .collect::<Vec<_>>();
        let original_live = frontier::require_mixed_prefix_at(
            tr,
            &refs,
            shared_files,
            shared_bytes,
            shared_debt_bytes,
        )
        .await?;
        if historical {
            super::require_historical_publications_at(tr, &members).await?;
        } else {
            let window = requests::window(tr, leader.namespace).await?;
            for (proof, debt) in &refs {
                checkpoint::require_published_at(tr, proof, debt, leader.namespace, Some(window))
                    .await?;
            }
        }
        if write {
            first
                .require_current(
                    tr,
                    leader,
                    active_volume::observed_at(tr, &leader.library_serial, leader.volume_id)
                        .await?
                        .1,
                )
                .await?;
        }
        let index = first.index;
        Ok(Self {
            published: PublishedDeferredGroup {
                leader: leader.clone(),
                base: crate::ltfs::volume::CommittedIndexConstruct {
                    volume_uuid: index.volume_uuid,
                    generation: index.generation,
                    location: index.location,
                    sha256: index.sha256,
                    incremental: index.incremental,
                },
                end: members.last().unwrap().0.admission.end_block,
                files: members.len(),
                bytes: members
                    .iter()
                    .try_fold(0u64, |total, (proof, _)| {
                        total.checked_add(proof.admission.original.expected_size)
                    })
                    .ok_or(CatalogError::Invalid("混合前沿容量溢出"))?,
                source: ordered_source_proof(&refs)?,
                after: members.last().unwrap().1.after_view,
                paged: false,
                group_count: 1,
                reservation: first.reservation,
            },
            receipts: members
                .iter()
                .map(|(proof, _)| proof.receipt.clone())
                .collect(),
            admissions: members
                .into_iter()
                .map(|(proof, _)| proof.admission)
                .collect(),
            original_live,
        })
    }
}

impl ManagedCatalog {
    pub(crate) async fn published_deferred_group(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<PublishedDeferredGroup> {
        let tr = self.db.create_trx()?;
        Self::published_deferred_group_at(&tr, leader, route, epoch, reservation).await
    }

    /// Selected typed continuation proves only its exact published head and
    /// final original, never reconstructing all prior bodies at reservation.
    pub(crate) async fn published_paged_deferred_group(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<PublishedDeferredGroup> {
        let tr = self.db.create_trx()?;
        let namespace = volume_write_binding::require_deferred_checkpoint_writer_at(
            &tr,
            &leader.library_serial,
            route,
            epoch,
            leader.volume_id,
            reservation,
        )
        .await?;
        if namespace != leader.namespace || leader.owner_epoch != epoch {
            return Err(CatalogError::OwnerFenced);
        }
        let proof = frontier::paged::checkpoint_head_at(&tr, leader).await?;
        let latest = frontier::paged::checkpoint_any_group_at(
            &tr,
            leader,
            proof.group_count - 1,
            &proof,
            false,
        )
        .await?;
        let (current_route, current_reservation, current_epoch) = match &latest {
            frontier::paged::CheckpointGroup::Typed(members) => {
                let admission = &members.first().ok_or(CatalogError::Incomplete)?.0.admission;
                (
                    admission.route,
                    admission.reservation,
                    admission.original.owner_epoch,
                )
            }
            frontier::paged::CheckpointGroup::Shared(group) => (
                group.plan().route,
                group.plan().reservation(),
                group.plan().members()[0].intent().owner_epoch,
            ),
        };
        if proof.first_leader != *leader
            || current_route != route
            || current_reservation != reservation
            || current_epoch != epoch
        {
            return Err(CatalogError::PoolBusy);
        }
        checkpoint::require_no_unregistered_checkpoint_at(&tr, leader).await?;
        Ok(PublishedDeferredGroup {
            leader: leader.clone(),
            base: crate::ltfs::volume::CommittedIndexConstruct {
                volume_uuid: proof.base.volume_uuid,
                generation: proof.base.generation,
                location: proof.base.location,
                sha256: proof.base.sha256,
                incremental: proof.base.incremental,
            },
            end: proof.end,
            files: usize::try_from(proof.files).map_err(|_| CatalogError::PoolBusy)?,
            bytes: proof.bytes,
            source: proof.source_proof,
            after: proof.after,
            paged: true,
            group_count: proof.group_count,
            reservation,
        })
    }

    async fn published_deferred_group_at(
        tr: &Transaction,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<PublishedDeferredGroup> {
        volume_write_binding::require_deferred_checkpoint_writer_at(
            tr,
            &leader.library_serial,
            route,
            epoch,
            leader.volume_id,
            reservation,
        )
        .await?;
        let (members, has_frontier) = checkpoint_common::load_at(tr, leader)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let first = &members[0].0.admission;
        if first.paged_visibility {
            let (_, proof) =
                Box::pin(frontier::paged::load_published_prefix_at(tr, leader)).await?;
            if proof.first_leader != *leader
                || first.route != route
                || first.reservation != reservation
                || leader.owner_epoch != epoch
            {
                return Err(CatalogError::PoolBusy);
            }
            checkpoint::require_no_unregistered_checkpoint_at(tr, leader).await?;
            return Ok(PublishedDeferredGroup {
                leader: leader.clone(),
                base: crate::ltfs::volume::CommittedIndexConstruct {
                    volume_uuid: proof.base.volume_uuid,
                    generation: proof.base.generation,
                    location: proof.base.location,
                    sha256: proof.base.sha256,
                    incremental: proof.base.incremental,
                },
                end: proof.end,
                files: proof.files as usize,
                bytes: proof.bytes,
                source: proof.source_proof,
                after: proof.after,
                paged: true,
                group_count: proof.group_count,
                reservation,
            });
        }
        if !has_frontier
            || !first.frontier_group
            || first.route != route
            || first.reservation != reservation
            || leader.owner_epoch != epoch
            || first.original != *leader
        {
            return Err(CatalogError::PoolBusy);
        }
        let refs = members
            .iter()
            .map(|(proof, debt)| (proof, debt))
            .collect::<Vec<_>>();
        let groups = checkpoint_common::groups(&members)
            .map(|members| members.iter().map(|(proof, _)| &proof.admission).collect())
            .collect::<Vec<_>>();
        require_checkpoint_groups_at(tr, &groups).await?;
        let group_count = groups.len() as u64;
        let window = requests::window(tr, leader.namespace).await?;
        for (proof, debt) in &refs {
            checkpoint::require_published_at(tr, proof, debt, leader.namespace, Some(window))
                .await?;
        }
        let index = first.index;
        first
            .require_current(
                tr,
                leader,
                active_volume::observed_at(tr, &leader.library_serial, leader.volume_id)
                    .await?
                    .1,
            )
            .await?;
        if tr
            .get(&super::record_key_for(leader, 13), false)
            .await?
            .is_some()
        {
            return Err(CatalogError::PoolBusy);
        }
        Ok(PublishedDeferredGroup {
            leader: leader.clone(),
            base: crate::ltfs::volume::CommittedIndexConstruct {
                volume_uuid: index.volume_uuid,
                generation: index.generation,
                location: index.location,
                sha256: index.sha256,
                incremental: index.incremental,
            },
            end: members.last().unwrap().0.admission.end_block,
            files: members.len(),
            bytes: members
                .iter()
                .try_fold(0u64, |total, (proof, _)| {
                    total.checked_add(proof.admission.original.expected_size)
                })
                .ok_or(CatalogError::Invalid("原正文前沿容量溢出"))?,
            source: checkpoint_common::source_proof(&refs)?,
            after: members.last().unwrap().1.after_view,
            paged: false,
            group_count,
            reservation,
        })
    }

    /// A physical closing-space check may find less usable capacity than
    /// the original logical debit. Only lower the observed budget while
    /// the exact original published frontier still owns every reservation.
    pub(crate) async fn reduce_deferred_write_space(
        &self,
        prior: &PublishedDeferredGroup,
        route: ActiveLibraryRoute,
        epoch: u64,
        remaining: u64,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let current =
            Self::published_deferred_group_at(&tr, &prior.leader, route, epoch, prior.reservation)
                .await?;
        if current != *prior {
            return Err(CatalogError::PoolBusy);
        }
        volume_write_binding::reduce_deferred_write_space_at(
            &tr,
            prior.leader.namespace,
            epoch,
            prior.base.into(),
            remaining,
        )
        .await?;
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }
}

pub(super) async fn retire_frontier_at(tr: &Transaction, intent: &ActiveFileIntent) -> Result<()> {
    frontier::retire_at(tr, intent).await
}

pub(super) fn require_same_group(
    expected: &[(DurableBodyEvidence, IndexDebt)],
    current: &[(DurableBodyEvidence, IndexDebt)],
) -> Result<()> {
    if expected.len() != current.len()
        || expected.iter().zip(current).any(
            |((left_proof, left_debt), (right_proof, right_debt))| {
                left_proof.encode() != right_proof.encode() || left_debt != right_debt
            },
        )
    {
        return Err(CatalogError::Corrupt("原延迟正文组证明或欠账改变"));
    }
    Ok(())
}

impl ManagedCatalog {
    /// Execute the original physical barrier, retain the device attempt and
    /// durably register the exact proof/debt/digests in one FDB transaction.
    /// Any error retains the local protected state for recovery.
    #[cfg(test)]
    pub(crate) async fn register_deferred_body(
        &self,
        written: VerifiedBodyAppend<'_>,
        volume: &mut LtfsVolume<'_>,
        digests: &body_layouts::VerifiedDeferredDigests,
    ) -> crate::error::Result<()> {
        let (admission, receipt) = written.parts();
        let reservation = admission.reservation;
        #[cfg(not(test))]
        if !volume.supports_deferred_execution() {
            volume.retain_deferred_body_attempt(reservation);
            return Err(crate::error::TapeError::Refused {
                reason: "延迟正文真实设备需要多数派逐命令执行许可".into(),
            });
        }
        if !admission.is_deferred() {
            volume.retain_deferred_body_attempt(reservation);
            return Err(crate::error::TapeError::ReadIntegrity(
                "原正文预约未启用延迟索引协议",
            ));
        }
        let draft = DurableBodyEvidence {
            admission: admission.clone(),
            receipt: receipt.clone(),
        };
        let preflight: Result<()> = async {
            let tr = self.db.create_trx()?;
            draft.require_registration_at(&tr).await?;
            if IndexDebt::load_at(&tr, &draft.admission.original)
                .await?
                .is_some()
            {
                return Err(CatalogError::Invalid(
                    "原延迟正文已经登记，必须使用原证明恢复",
                ));
            }
            Ok(())
        }
        .await;
        if let Err(error) = preflight {
            volume.retain_deferred_body_attempt(reservation);
            return Err(crate::error::TapeError::Catalog(error.to_string()));
        }
        let confirmed = IndexDebt::confirm(written, volume, digests);
        volume.retain_deferred_body_attempt(reservation);
        let (evidence, debt) = confirmed?;
        let result: Result<()> = async {
            let tr = self.db.create_trx()?;
            debt.store_at(&evidence, &tr, digests.hashes()).await?;
            tr.commit().await.map_err(foundationdb::FdbError::from)?;
            Ok(())
        }
        .await;
        result.map_err(|error| crate::error::TapeError::Catalog(error.to_string()))?;
        let source = DeferredBodySource::from_evidence(&evidence, &debt)
            .map_err(|error| crate::error::TapeError::Catalog(error.to_string()))?;
        let base = evidence.admission.index;
        volume.activate_registered_deferred_body(
            reservation,
            crate::ltfs::volume::CommittedIndexConstruct {
                volume_uuid: base.volume_uuid,
                generation: base.generation,
                location: base.location,
                sha256: base.sha256,
                incremental: base.incremental,
            },
            evidence.admission.end_block,
            source.proof,
            debt.after_view,
        )
    }

    /// Complete one physical body barrier and register every original member
    /// and the immutable ordered manifest in the same transaction.
    pub(crate) async fn register_deferred_group(
        &self,
        volume: &mut LtfsVolume<'_>,
        members: &[PreparedDeferredMember],
    ) -> crate::error::Result<()> {
        self.register_deferred_group_with_manifest(volume, members, DeferredManifestFormat::Legacy)
            .await
    }

    /// Stage immutable membership rows before issuing the body barrier. Each
    /// retryable transaction writes at most two rows and checks the original
    /// group reservations and writer. There is no physical side effect in
    /// the retry closure. The sealed exact manifest is still absent.
    async fn stage_manifest_pages(
        &self,
        members: &[PreparedDeferredMember],
        rows: &paged_manifest::Rows,
        count: usize,
    ) -> Result<()> {
        let first = &members.first().ok_or(CatalogError::Incomplete)?.evidence;
        if !first.admission.paged_group || count > rows.len() {
            return Err(CatalogError::Invalid("原正文组暂存版本或页数不同"));
        }
        let key = group_key(&first.admission.original);
        let admissions = members
            .iter()
            .map(|member| &member.evidence.admission)
            .collect::<Vec<_>>();
        const STAGED_ROWS_PER_TRANSACTION: usize = 2;
        for start in (0..count).step_by(STAGED_ROWS_PER_TRANSACTION) {
            let end = (start + STAGED_ROWS_PER_TRANSACTION).min(count);
            let key = &key;
            let admissions = &admissions;
            self.db
                .run(|tr, _| async move {
                    use foundationdb::options::TransactionOption;
                    tr.set_option(TransactionOption::Timeout(2000))?;
                    tr.set_option(TransactionOption::RetryLimit(3))?;
                    let result = async {
                        super::super::require_exact_group_at(&tr, admissions).await?;
                        first.require_registration_at(&tr).await?;
                        let staged =
                            paged_manifest::require_staged_prefix_at(&tr, key, rows).await?;
                        if staged < start {
                            return Err(CatalogError::Corrupt("原分页正文组暂存页缺失"));
                        }
                        for (key, value) in rows.iter().take(end).skip(staged) {
                            tr.set(key, value);
                        }
                        Ok(())
                    }
                    .await;
                    requests::retry_result(result)
                })
                .await??;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(in crate::managed_catalog) async fn fixture_register_paged_group_lost_reply(
        &self,
        volume: &mut LtfsVolume<'_>,
        members: &[PreparedDeferredMember],
        stop_after: usize,
    ) -> crate::error::Result<()> {
        self.register_deferred_group_inner(
            volume,
            members,
            DeferredManifestFormat::PagedRegistration,
            None,
            Some(stop_after),
            None,
        )
        .await
    }

    #[cfg(test)]
    pub(in crate::managed_catalog) async fn fixture_register_paged_group_after_stage(
        &self,
        volume: &mut LtfsVolume<'_>,
        members: &[PreparedDeferredMember],
        hook: &(dyn Fn() -> crate::error::Result<()> + Sync),
    ) -> crate::error::Result<()> {
        self.register_deferred_group_inner(
            volume,
            members,
            DeferredManifestFormat::PagedRegistration,
            None,
            None,
            Some(hook),
        )
        .await
    }

    #[cfg(test)]
    pub(in crate::managed_catalog) async fn fixture_stage_deferred_manifest(
        &self,
        members: &[PreparedDeferredMember],
        count: usize,
    ) -> Result<paged_manifest::Rows> {
        let refs = members
            .iter()
            .map(|member| (&member.evidence, &member.debt))
            .collect::<Vec<_>>();
        let (_, rows) = build_group_manifest(&refs, DeferredManifestFormat::AuthoritativePages)?;
        self.stage_manifest_pages(members, &rows, count).await?;
        let tr = self.db.create_trx()?;
        let key = group_key(&members[0].evidence.admission.original);
        let stored = paged_manifest::require_staged_prefix_at(&tr, &key, &rows).await?;
        Ok(rows[..stored].to_vec())
    }

    pub(crate) async fn register_deferred_group_with_manifest(
        &self,
        volume: &mut LtfsVolume<'_>,
        members: &[PreparedDeferredMember],
        format: DeferredManifestFormat,
    ) -> crate::error::Result<()> {
        self.register_deferred_group_inner(
            volume,
            members,
            format,
            None,
            #[cfg(test)]
            None,
            #[cfg(test)]
            None,
        )
        .await
    }

    /// Register and publish one complete original paged group on the worker's
    /// still-held physical append channel. No canonical/index writes occur.
    pub(crate) async fn register_and_publish_finished_paged_group(
        &self,
        volume: &mut LtfsVolume<'_>,
        members: &[PreparedDeferredMember],
        witness: crate::ltfs::volume::SharedBodyEnd,
        prior: Option<&PublishedDeferredGroup>,
    ) -> crate::error::Result<Vec<PublishOutcome>> {
        let catalog = |error: CatalogError| crate::error::TapeError::Catalog(error.to_string());
        let first = members
            .first()
            .ok_or_else(|| catalog(CatalogError::Incomplete))?;
        self.register_deferred_group_inner(
            volume,
            members,
            DeferredManifestFormat::PagedRegistration,
            Some(witness),
            #[cfg(test)]
            None,
            #[cfg(test)]
            None,
        )
        .await?;
        let refs = members
            .iter()
            .map(|member| (&member.evidence, &member.debt))
            .collect::<Vec<_>>();
        let source = ordered_source_proof(&refs).map_err(catalog)?;
        let admission = &first.evidence.admission;
        let (physical_source, groups) = if let Some(prior) = prior {
            if !prior.paged {
                return Err(catalog(CatalogError::PoolBusy));
            }
            (
                Sha256::new()
                    .chain_update(b"tape-rs/deferred-common-checkpoint/1")
                    .chain_update(prior.source)
                    .chain_update(source)
                    .finalize()
                    .into(),
                prior
                    .group_count
                    .checked_add(1)
                    .ok_or_else(|| catalog(CatalogError::PoolBusy))?,
            )
        } else {
            (source, 1)
        };
        let (device, witness) = volume.registered_paged_publication_device(
            physical_source,
            groups,
            admission.reservation,
        )?;
        let lane =
            directory_overlay::TypedPublicationLane::capture(device, source).map_err(catalog)?;
        volume.require_paged_registration_witness(&witness)?;
        self.publish_typed_deferred_group(
            &admission.original,
            admission.route,
            admission.original.owner_epoch,
            admission.reservation,
            &lane,
        )
        .await
        .map_err(catalog)
    }

    async fn register_deferred_group_inner(
        &self,
        volume: &mut LtfsVolume<'_>,
        members: &[PreparedDeferredMember],
        format: DeferredManifestFormat,
        finished_witness: Option<crate::ltfs::volume::SharedBodyEnd>,
        #[cfg(test)] stop_after: Option<usize>,
        #[cfg(test)] after_stage: Option<&(dyn Fn() -> crate::error::Result<()> + Sync)>,
    ) -> crate::error::Result<()> {
        let catalog = |error: CatalogError| crate::error::TapeError::Catalog(error.to_string());
        let first = members
            .first()
            .ok_or_else(|| catalog(CatalogError::Incomplete))?;
        #[cfg(not(test))]
        if members.iter().any(|member| {
            member.evidence.admission.paged_registration
                && !member.evidence.admission.paged_visibility
        }) {
            return Err(catalog(CatalogError::Invalid("分页正文登记尚未启用")));
        }
        let reservation = first.evidence.admission.reservation;
        let result = async {
            let paged = matches!(
                format,
                DeferredManifestFormat::AuthoritativePages
                    | DeferredManifestFormat::PagedRegistration
            );
            if first.evidence.admission.paged_registration
                != (format == DeferredManifestFormat::PagedRegistration)
            {
                return Err(catalog(CatalogError::Invalid(
                    "分页正文原登记准入版本与封存格式不同",
                )));
            }
            if first.evidence.admission.paged_group != paged {
                return Err(catalog(CatalogError::Invalid(
                    "正文组准入版本与封存格式不同",
                )));
            }
            #[cfg(not(test))]
            if !volume.supports_deferred_execution() {
                return Err(crate::error::TapeError::Refused {
                    reason: "延迟正文组缺少多数派逐命令执行许可".into(),
                });
            }
            let refs = members
                .iter()
                .map(|member| (&member.evidence, &member.debt))
                .collect::<Vec<_>>();
            let proof = ordered_source_proof(&refs).map_err(catalog)?;
            let last = members.last().expect("nonempty group");
            let base = first.evidence.admission.index;
            let end = last.evidence.admission.end_block;
            if !first.evidence.admission.is_grouped()
                || base != volume.committed_index_construct().into()
                || first.debt.base_view != volume.deferred_group_base_view()?
                || last.debt.after_view
                    != view_fingerprint(volume.staged_index()).map_err(catalog)?
                || volume.append_position() != end
            {
                return Err(crate::error::TapeError::ReadIntegrity(
                    "延迟正文组与实际工作目录或末块不同",
                ));
            }
            let admissions = refs
                .iter()
                .map(|(evidence, _)| &evidence.admission)
                .collect::<Vec<_>>();
            let mut witness = if let Some(witness) = finished_witness {
                if !first.evidence.admission.paged_visibility {
                    return Err(catalog(CatalogError::Invalid(
                        "原固定写入证明须绑定分页准入",
                    )));
                }
                volume.require_paged_registration_witness(&witness)?;
                Some(witness)
            } else {
                first
                    .evidence
                    .admission
                    .paged_visibility
                    .then(|| volume.paged_body_end_witness(reservation, end))
                    .transpose()?
            };
            for member in members {
                if member.evidence.receipt.size > MAX_UPLOAD_DIGEST_BYTES {
                    let source = DeferredBodySource::from_evidence(&member.evidence, &member.debt)
                        .map_err(catalog)?;
                    let (binding, _) =
                        body_layouts::CopyLayoutBinding::from_deferred(&source).map_err(catalog)?;
                    body_layouts::paged_digests::verify(self, &binding)
                        .await
                        .map_err(catalog)?;
                    segment_proof::verify_large(
                        self,
                        &member.evidence.admission,
                        member.digests.segment_seal,
                    )
                    .await
                    .map_err(catalog)?;
                }
            }
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            super::super::require_exact_group_at(&tr, &admissions)
                .await
                .map_err(catalog)?;
            require_segments_at(&tr, &admissions, members)
                .await
                .map_err(catalog)?;
            if !paged
                && group_manifest_exists(&tr, &first.evidence.admission.original)
                    .await
                    .map_err(catalog)?
            {
                return Err(catalog(CatalogError::Corrupt("原延迟正文组已有封存记录")));
            }
            // Bound outstanding reads and consume errors in original member
            // order. Nothing is staged or sent to the drive until all pass.
            {
                use futures_util::{StreamExt, TryStreamExt, stream};
                let tx = &tr;
                stream::iter(members.iter())
                    .map(|member| async move {
                        let evidence = &member.evidence;
                        let (current, saved) = tokio::join!(
                            evidence.require_registration_at(tx),
                            IndexDebt::load_at(tx, &evidence.admission.original),
                        );
                        current?;
                        if saved?.is_some() {
                            return Err(CatalogError::Invalid("原正文组已有持久证明"));
                        }
                        Ok(())
                    })
                    .buffered(8)
                    .try_for_each(|()| async { Ok(()) })
                    .await
                    .map_err(catalog)?;
            }
            if first.evidence.admission.frontier_group && format != DeferredManifestFormat::Frontier
            {
                return Err(catalog(CatalogError::Invalid("前沿原组须使用对应清单")));
            }
            if format == DeferredManifestFormat::Frontier {
                frontier::require_new_at(&tr, &refs)
                    .await
                    .map_err(catalog)?;
            }
            let key = group_key(&first.evidence.admission.original);
            let (manifest, pages) = build_group_manifest(&refs, format).map_err(catalog)?;
            drop(tr);
            if paged {
                self.stage_manifest_pages(members, &pages, pages.len())
                    .await
                    .map_err(catalog)?;
            }
            let registration_plan = if format == DeferredManifestFormat::PagedRegistration {
                Some(
                    paged_registration::stage(self, members, &manifest, &pages)
                        .await
                        .map_err(catalog)?,
                )
            } else {
                None
            };
            #[cfg(test)]
            if let Some(hook) = after_stage {
                hook()?;
            }
            if let Some(witness) = &mut witness {
                volume.persist_paged_body_append(witness)?;
            } else if admissions
                .iter()
                .all(|admission| admission.original.expected_size == 0)
            {
                volume.require_empty_deferred_body(reservation, end)?;
            } else {
                volume.persist_original_body_append(reservation, end)?;
            }
            volume.retain_deferred_body_attempt(reservation);
            if let Some(plan) = &registration_plan {
                paged_registration::observe_barrier(
                    self,
                    members,
                    &pages,
                    plan,
                    volume,
                    witness.as_ref(),
                )
                .await
                .map_err(catalog)?;
                paged_registration::resume(
                    self,
                    &first.evidence.admission.original,
                    first.evidence.admission.route,
                    first.evidence.admission.original.owner_epoch,
                    reservation,
                    #[cfg(test)]
                    stop_after,
                )
                .await
                .map_err(catalog)?;
                if let Some(witness) = &witness {
                    volume.require_paged_registration_witness(witness)?;
                }
                volume.activate_registered_deferred_body(
                    reservation,
                    crate::ltfs::volume::CommittedIndexConstruct {
                        volume_uuid: base.volume_uuid,
                        generation: base.generation,
                        location: base.location,
                        sha256: base.sha256,
                        incremental: base.incremental,
                    },
                    end,
                    proof,
                    last.debt.after_view,
                )?;
                if let Some(witness) = &witness {
                    volume.require_paged_registration_witness(witness)?;
                }
                return Ok(());
            }
            for member in members {
                if member.evidence.receipt.size > MAX_UPLOAD_DIGEST_BYTES {
                    let source = DeferredBodySource::from_evidence(&member.evidence, &member.debt)
                        .map_err(catalog)?;
                    let (binding, _) =
                        body_layouts::CopyLayoutBinding::from_deferred(&source).map_err(catalog)?;
                    body_layouts::paged_digests::verify(self, &binding)
                        .await
                        .map_err(catalog)?;
                    segment_proof::verify_large(
                        self,
                        &member.evidence.admission,
                        member.digests.segment_seal,
                    )
                    .await
                    .map_err(catalog)?;
                }
            }
            let mut tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            let mut retries = 0;
            loop {
                super::super::require_exact_group_at(&tr, &admissions)
                    .await
                    .map_err(catalog)?;
                require_segments_at(&tr, &admissions, members)
                    .await
                    .map_err(catalog)?;
                for member in members {
                    member
                        .debt
                        .store_at(&member.evidence, &tr, member.digests.hashes())
                        .await
                        .map_err(catalog)?;
                }
                if format == DeferredManifestFormat::AuthoritativePages {
                    if paged_manifest::require_staged_prefix_at(&tr, &key, &pages)
                        .await
                        .map_err(catalog)?
                        != pages.len()
                    {
                        return Err(catalog(CatalogError::Incomplete));
                    }
                    tr.set(&key, &manifest);
                } else {
                    store_group_manifest(&tr, &key, &manifest, &pages)
                        .await
                        .map_err(catalog)?;
                }
                if format == DeferredManifestFormat::Frontier {
                    frontier::register_at(&tr, &refs).await.map_err(catalog)?;
                }
                segment_proof::clear_at(&tr, &first.evidence.admission.original);
                match tr.commit().await {
                    Ok(_) => break,
                    // The physical barrier has already succeeded. Retry only
                    // the metadata transaction and never issue the barrier twice.
                    Err(error) if error.is_retryable_not_committed() && retries < 3 => {
                        retries += 1;
                        tr = error
                            .on_error()
                            .await
                            .map_err(CatalogError::from)
                            .map_err(catalog)?;
                    }
                    Err(error) => return Err(catalog(foundationdb::FdbError::from(error).into())),
                }
            }
            volume.activate_registered_deferred_body(
                reservation,
                crate::ltfs::volume::CommittedIndexConstruct {
                    volume_uuid: base.volume_uuid,
                    generation: base.generation,
                    location: base.location,
                    sha256: base.sha256,
                    incremental: base.incremental,
                },
                end,
                proof,
                last.debt.after_view,
            )
        }
        .await;
        if result.is_err() {
            volume.retain_deferred_body_attempt(reservation);
        }
        result
    }

    pub(crate) async fn publish_deferred_group(
        &self,
        leader: &ActiveFileIntent,
    ) -> Result<Vec<PublishOutcome>> {
        let tr = self.db.create_trx()?;
        let members = load_ordered_group(&tr, leader)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        drop(tr);
        self.publish_ordered_group_inner(leader, &members, None)
            .await
    }

    pub(super) async fn publish_ordered_group_inner(
        &self,
        leader: &ActiveFileIntent,
        members: &[(DurableBodyEvidence, IndexDebt)],
        takeover: Option<(
            ActiveLibraryRoute,
            u64,
            crate::scsi::reservation::ReservationKey,
        )>,
    ) -> Result<Vec<PublishOutcome>> {
        #[cfg(not(test))]
        if members
            .iter()
            .any(|(proof, _)| proof.admission.paged_registration)
        {
            // Typed publication requires its own authenticated visibility marker.
            return Err(CatalogError::Incomplete);
        }
        let mut attrs = Vec::with_capacity(members.len());
        for (_, debt) in members {
            let value = NodeAttributes::from_file(&debt.file)?;
            self.upload_attributes(leader.namespace, &value).await?;
            attrs.push(value);
        }
        for (evidence, debt) in members {
            if evidence.receipt.size > MAX_UPLOAD_DIGEST_BYTES {
                let source = DeferredBodySource::from_evidence(evidence, debt)?;
                let (binding, _) = body_layouts::CopyLayoutBinding::from_deferred(&source)?;
                body_layouts::paged_digests::verify(self, &binding).await?;
            }
        }
        let mut tr = self.db.create_trx()?;
        let mut retries = 0;
        loop {
            let mut published = 0;
            for (evidence, debt) in members {
                let source = DeferredBodySource::from_evidence(evidence, debt)?;
                if tr.get(&source.publication_key(), false).await?.is_some() {
                    published += 1;
                }
            }
            if published != 0 && published != members.len() {
                return Err(CatalogError::Corrupt("原延迟正文组仅发布部分成员"));
            }
            let first = &members.first().ok_or(CatalogError::Incomplete)?.0;
            let (current, has_frontier) = if published != 0 && first.admission.is_grouped() {
                // Check the same live reservations (or settlement history) as a
                // lost-reply query, even if a sibling's original claim vanished.
                let request = leader.request();
                let attempt = active_file_attempt_at(&tr, &request).await?;
                let mut confirmed =
                    confirmed_group_at(&tr, &request, &first.receipt, attempt.as_ref())
                        .await?
                        .ok_or(CatalogError::PoolBusy)?;
                // A completed common checkpoint proves both original groups.
                // The original publication response still covers only its own
                // immutable members, even when the physical history is shared.
                if attempt.is_none() && first.admission.frontier_group {
                    require_historical_publications_at(&tr, &confirmed).await?;
                    confirmed.retain(|(proof, _)| proof.admission.batch == first.admission.batch);
                }
                (confirmed, false)
            } else {
                load_ordered_group_with_frontier(&tr, leader)
                    .await?
                    .ok_or(CatalogError::Incomplete)?
            };
            require_same_group(members, &current)?;
            if published == 0 && first.admission.is_grouped() {
                super::super::require_exact_group_at(
                    &tr,
                    &members
                        .iter()
                        .map(|(evidence, _)| &evidence.admission)
                        .collect::<Vec<_>>(),
                )
                .await?;
            }
            let mut outcomes = Vec::with_capacity(members.len());
            for ((evidence, debt), attributes) in members.iter().zip(&attrs) {
                let outcome = debt
                    .publish_single_at::<false>(evidence, &tr, attributes, takeover, None, None)
                    .await?;
                if !matches!(
                    outcome,
                    PublishOutcome::Applied(_) | PublishOutcome::AlreadyApplied(_)
                ) {
                    return Err(CatalogError::Incomplete);
                }
                outcomes.push(outcome);
            }
            if published == 0 && has_frontier {
                let refs = members
                    .iter()
                    .map(|(evidence, debt)| (evidence, debt))
                    .collect::<Vec<_>>();
                frontier::publish_at(&tr, &refs).await?;
            }
            // All member publications share one FDB transaction; a failure cannot
            // expose a prefix of the group.
            match tr.commit().await {
                Ok(_) => return Ok(outcomes),
                Err(error) if error.is_retryable_not_committed() && retries < 3 => {
                    retries += 1;
                    tr = error.on_error().await?;
                }
                Err(error) => return Err(foundationdb::FdbError::from(error).into()),
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn publish_registered_deferred_body(
        &self,
        intent: &ActiveFileIntent,
    ) -> Result<PublishOutcome> {
        let mut results = self.publish_deferred_group(intent).await?;
        if results.len() != 1 {
            return Err(CatalogError::Corrupt("单文件测试原发布成员数不同"));
        }
        Ok(results.remove(0))
    }
}

#[cfg(test)]
impl ManagedCatalog {
    // This fixture supplies synthetic media metadata solely to exercise the
    // actual FDB authority and atomic proof/debt registration transaction.
    pub(in crate::managed_catalog) async fn fixture_register_durable_body_debt(
        &self,
        admission: &BodyAppendAdmission,
    ) -> Result<bool> {
        let intent = &admission.original;
        let path = intent.ltfs_path()?;
        let mut base =
            LtfsIndex::empty(intent.volume_id, "debt-fixture".into(), admission.partition);
        base.generation = admission.index.generation;
        base.incremental = admission.index.incremental;
        base.self_location = admission.index.location;
        let time = "2026-12-16T00:00:00.000000000Z".to_string();
        base.update_time = time.clone();
        base.root.meta.creation_time = time.clone();
        base.root.meta.change_time = time.clone();
        base.root.meta.modify_time = time.clone();
        base.root.meta.access_time = time.clone();
        base.root.meta.backup_time = time;
        let mut staged = base.clone();
        let mut file = FileNode {
            name: String::from_utf8(intent.name.clone()).unwrap(),
            length: intent.expected_size,
            meta: base.root.meta.clone(),
            extents: vec![Extent {
                partition: admission.partition,
                start_block: admission.start_block,
                byte_offset: 0,
                byte_count: intent.expected_size,
                file_offset: 0,
            }],
            ..Default::default()
        };
        file.meta.file_uid = base.highest_file_uid + 1;
        let ContentDigest::Sha256(digest) = intent.expected_digest else {
            unreachable!()
        };
        file.set_xattr(
            crate::ltfs::index::XATTR_SHA256,
            &digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
        );
        let receipt = physical::prepare_file_node(&path, intent, &file)?.receipt;
        staged.highest_file_uid = file.meta.file_uid;
        staged.root.files.push(file);
        let evidence = DurableBodyEvidence {
            admission: admission.clone(),
            receipt,
        };
        let digests = if intent.expected_size > MAX_UPLOAD_DIGEST_BYTES {
            // Synthetic media evidence: build the real paginated metadata
            // for the fixture without allocating or pretending to write a
            // >64 GiB body. Each page has a distinct recognizable digest.
            let identity = body_layouts::paged_digests::Identity::original(intent)?;
            let mut forest = body_layouts::paged_digests::Forest::default();
            let mut remaining = intent
                .expected_size
                .div_ceil(body_layouts::RANGE_CHUNK_BYTES);
            for page in 0..body_layouts::paged_digests::page_count(intent.expected_size) {
                let count = remaining.min(1024);
                let tr = self.db.create_trx()?;
                forest
                    .stage(&tr, &identity, &vec![[page as u8; 32]; count as usize])
                    .await?;
                tr.commit().await.map_err(foundationdb::FdbError::from)?;
                remaining -= count;
            }
            let ContentDigest::Sha256(whole) = intent.expected_digest else {
                unreachable!()
            };
            body_layouts::VerifiedDeferredDigests::fixture_paged(
                intent.expected_size,
                whole,
                forest.finish(&identity)?,
            )
        } else {
            let contents = vec![0x42; intent.expected_size as usize];
            let mut reader = body_layouts::DeferredUploadDigests::new(
                &contents[..],
                intent.expected_size,
                intent.expected_digest,
            )?;
            std::io::copy(&mut reader, &mut std::io::sink())
                .map_err(|_| CatalogError::Invalid("合成正文摘要失败"))?;
            reader.finish()?
        };
        let debt = IndexDebt::capture(&evidence, admission.index, &base, &staged, &digests)?;
        let tr = self.db.create_trx()?;
        let inserted = debt.store_at(&evidence, &tr, digests.hashes()).await?;
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        let tr = self.db.create_trx()?;
        let (saved_proof, saved_debt) = IndexDebt::load_at(&tr, intent)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if saved_proof.encode() != evidence.encode() || saved_debt != debt {
            return Err(CatalogError::Corrupt("索引欠账重读与原记录不符"));
        }
        Ok(inserted)
    }

    pub(in crate::managed_catalog) async fn fixture_publish_deferred_body(
        &self,
        intent: &ActiveFileIntent,
    ) -> Result<PublishOutcome> {
        self.publish_registered_deferred_body(intent).await
    }

    pub(in crate::managed_catalog) async fn fixture_toggle_deferred_digest_page(
        &self,
        intent: &ActiveFileIntent,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let (proof, debt) = IndexDebt::load_at(&tr, intent)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let source = DeferredBodySource::from_evidence(&proof, &debt)?;
        let (binding, _) = body_layouts::CopyLayoutBinding::from_deferred(&source)?;
        let key = if intent.expected_size > MAX_UPLOAD_DIGEST_BYTES {
            body_layouts::paged_digests::fixture_page_key(
                &binding,
                body_layouts::paged_digests::page_count(intent.expected_size) - 1,
            )?
        } else {
            body_layouts::fixture_range_key(&binding, 0)?
        };
        let mut bytes = tr
            .get(&key, false)
            .await?
            .ok_or(CatalogError::Incomplete)?
            .to_vec();
        bytes[0] ^= 1;
        tr.set(&key, &bytes);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }

    pub(in crate::managed_catalog) async fn fixture_paged_group_rows(
        &self,
        intent: &ActiveFileIntent,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let tr = self.db.create_trx()?;
        Ok(paged_manifest::read_group_at(&tr, &group_key(intent))
            .await?
            .ok_or(CatalogError::Incomplete)?
            .1)
    }

    pub(in crate::managed_catalog) async fn fixture_group_frontier(
        &self,
        intent: &ActiveFileIntent,
    ) -> Result<Option<Vec<u8>>> {
        let tr = self.db.create_trx()?;
        Ok(tr
            .get(&frontier::group_key(intent), false)
            .await?
            .map(|raw| raw.to_vec()))
    }

    pub(in crate::managed_catalog) async fn fixture_live_frontier(
        &self,
        intent: &ActiveFileIntent,
    ) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        let tr = self.db.create_trx()?;
        let key = live_frontier_key(intent.namespace, intent.volume_id);
        Ok(tr.get(&key, false).await?.map(|raw| (key, raw.to_vec())))
    }

    pub(in crate::managed_catalog) async fn fixture_group_manifest_version(
        &self,
        intent: &ActiveFileIntent,
    ) -> Result<u8> {
        let tr = self.db.create_trx()?;
        let raw = tr
            .get(&group_key(intent), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        raw.get(32)
            .copied()
            .ok_or(CatalogError::Corrupt("原延迟正文组格式缺失"))
    }

    pub(in crate::managed_catalog) async fn fixture_validate_group_manifest(
        &self,
        intent: &ActiveFileIntent,
    ) -> Result<usize> {
        let tr = self.db.create_trx()?;
        Ok(load_ordered_group(&tr, intent)
            .await?
            .ok_or(CatalogError::Incomplete)?
            .len())
    }

    pub(in crate::managed_catalog) async fn fixture_toggle_group_manifest(
        &self,
        intent: &ActiveFileIntent,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let key = group_key(intent);
        let mut value = tr
            .get(&key, false)
            .await?
            .ok_or(CatalogError::Incomplete)?
            .to_vec();
        value[0] ^= 1;
        tr.set(&key, &value);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }

    pub(in crate::managed_catalog) async fn fixture_set_orphan_group_debt(
        &self,
        intent: &ActiveFileIntent,
        present: bool,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let key = key_for(intent);
        if present {
            tr.set(&key, b"orphan debt");
        } else {
            tr.clear(&key);
        }
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }

    pub(in crate::managed_catalog) async fn fixture_toggle_deferred_debt_base(
        &self,
        intent: &ActiveFileIntent,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let (proof, mut debt) = IndexDebt::load_at(&tr, intent)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        debt.base_view[0] ^= 1;
        tr.set(&key_for(intent), &debt.encode(&proof)?);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }

    pub(in crate::managed_catalog) async fn fixture_remove_deferred_digest_page(
        &self,
        intent: &ActiveFileIntent,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let (proof, debt) = IndexDebt::load_at(&tr, intent)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let source = DeferredBodySource::from_evidence(&proof, &debt)?;
        let (binding, _) = body_layouts::CopyLayoutBinding::from_deferred(&source)?;
        let key = if intent.expected_size > MAX_UPLOAD_DIGEST_BYTES {
            body_layouts::paged_digests::fixture_page_key(
                &binding,
                body_layouts::paged_digests::page_count(intent.expected_size) - 1,
            )?
        } else {
            body_layouts::fixture_range_key(&binding, 0)?
        };
        tr.clear(&key);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }

    pub(in crate::managed_catalog) async fn fixture_remove_deferred_body_proof(
        &self,
        intent: &ActiveFileIntent,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        tr.clear(&super::key_for(intent));
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }

    pub(in crate::managed_catalog) async fn fixture_check_durable_body_debt_conflicts(
        &self,
        intent: &ActiveFileIntent,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let (proof, debt) = IndexDebt::load_at(&tr, intent)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let source = DeferredBodySource::from_evidence(&proof, &debt)?;
        let (binding, _) = body_layouts::CopyLayoutBinding::from_deferred(&source)?;
        let digests = body_layouts::load_deferred_digests_at(&tr, &binding).await?;
        let proof_bytes = proof.encode();
        let debt_bytes = debt.encode(&proof)?;
        let proof_key = proof.key();
        let debt_key = key_for(intent);
        for (missing, bytes) in [(&proof_key, &proof_bytes), (&debt_key, &debt_bytes)] {
            let tr = self.db.create_trx()?;
            tr.clear(missing);
            tr.commit().await.map_err(foundationdb::FdbError::from)?;
            let tr = self.db.create_trx()?;
            assert!(IndexDebt::load_at(&tr, intent).await.is_err());
            assert!(debt.store_at(&proof, &tr, &digests).await.is_err());
            // Commit even after the domain rejection to prove no repair write
            // was staged in the failed transaction.
            tr.commit().await.map_err(foundationdb::FdbError::from)?;
            let tr = self.db.create_trx()?;
            assert!(tr.get(missing, false).await?.is_none());
            tr.set(missing, bytes);
            tr.commit().await.map_err(foundationdb::FdbError::from)?;
        }
        let mut conflicting = debt;
        conflicting.base_view[0] ^= 1;
        let tr = self.db.create_trx()?;
        assert!(conflicting.store_at(&proof, &tr, &digests).await.is_err());
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        let tr = self.db.create_trx()?;
        assert_eq!(
            tr.get(&proof_key, false).await?.as_deref(),
            Some(proof_bytes.as_slice())
        );
        assert_eq!(
            tr.get(&debt_key, false).await?.as_deref(),
            Some(debt_bytes.as_slice())
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_debt_budget_has_an_independent_four_mib_limit() {
        assert!(require_group_debt_budget(4 * 1024 * 1024 - 1).is_ok());
        assert!(require_group_debt_budget(4 * 1024 * 1024).is_ok());
        assert!(require_group_debt_budget(4 * 1024 * 1024 + 1).is_err());
    }

    use crate::ltfs::mkltfs::{MkltfsOptions, mkltfs};
    use crate::scsi::onboarding_test_fixture::{SimCartridge, SimLibrary};
    use crate::scsi::reservation::{ReservationKey, fence};

    #[test]
    fn original_debt_replays_file_and_implicit_parents_without_advancing_index() {
        let library = SimLibrary::new(1, 2, 1);
        library
            .insert_cartridge(SimCartridge::blank("D00002L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("D00002L8", 0).unwrap();
        let device = library.drive(0);
        mkltfs(&device, &MkltfsOptions::default()).unwrap();
        let reservation = ReservationKey::new(1, 1);
        fence(&device, reservation).unwrap();
        let mut volume = LtfsVolume::mount(&device).unwrap();
        volume.set_reservation_guard(Some(reservation));
        let old = vec![0x19; volume.block_size() as usize];
        volume
            .append_managed_file("/new/old", &mut &old[..], None, old.len() as u64, 8)
            .unwrap();
        volume.sync_batch().unwrap();
        let start = volume.body_append_start().unwrap();
        let (mut intent, route, _) = super::super::super::tests::original();
        let data = vec![0x3a; start.block_size as usize];
        intent.parent_path = b"/new/inner".to_vec();
        intent.volume_id = start.index.volume_uuid;
        intent.volume_generation = start.index.generation + 1;
        intent.expected_size = data.len() as u64;
        intent.expected_digest = ContentDigest::Sha256(Sha256::digest(&data).into());
        let path = intent.ltfs_path().unwrap();
        let admission = BodyAppendAdmission::new(route, Uuid::new_v4(), &start, &intent).unwrap();
        let mut reader = body_layouts::DeferredUploadDigests::new(
            &data[..],
            intent.expected_size,
            intent.expected_digest,
        )
        .unwrap();
        volume
            .append_managed_file(&path, &mut reader, None, intent.expected_size, 8)
            .unwrap();
        let digests = reader.finish().unwrap();
        let prepared =
            crate::managed_catalog::prepare_active_file(&volume, &path, &intent).unwrap();
        let written = admission
            .require_written(&volume, &path, &prepared.receipt)
            .unwrap();
        let (evidence, debt) = IndexDebt::confirm(written, &mut volume, &digests).unwrap();
        let before = VIEW_FINGERPRINT_CALLS.with(std::cell::Cell::get);
        let captured = IndexDebt::capture(
            &evidence,
            admission.index,
            volume.index(),
            volume.staged_index(),
            &digests,
        )
        .unwrap();
        assert_eq!(captured, debt);
        assert_eq!(
            VIEW_FINGERPRINT_CALLS.with(std::cell::Cell::get) - before,
            2
        );
        let bytes = debt.encode(&evidence).unwrap();
        assert_ne!(key_for(&intent), evidence.key());
        let decoded = IndexDebt::decode(&evidence, &bytes).unwrap();
        let before = VIEW_FINGERPRINT_CALLS.with(std::cell::Cell::get);
        let replayed = decoded
            .replay(&evidence, admission.index, volume.index())
            .unwrap();
        assert_eq!(
            VIEW_FINGERPRINT_CALLS.with(std::cell::Cell::get) - before,
            2
        );
        assert_eq!(replayed.root, volume.staged_index().root);
        assert_eq!(
            replayed.highest_file_uid,
            volume.staged_index().highest_file_uid
        );
        assert_eq!(replayed.generation, start.index.generation);
        assert_eq!(replayed.self_location, start.index.location);
        assert!(
            decoded
                .replay(&evidence, admission.index, &replayed)
                .is_err()
        );
        let mut corrupt = bytes.clone();
        corrupt[0] ^= 1;
        assert!(IndexDebt::decode(&evidence, &corrupt).is_err());
        let mut unrelated = volume.staged_index().clone();
        unrelated.root.meta.readonly = !unrelated.root.meta.readonly;
        assert!(
            IndexDebt::capture(
                &evidence,
                admission.index,
                volume.index(),
                &unrelated,
                &digests
            )
            .is_err()
        );
        let mut wrong = volume.index().clone();
        wrong.highest_file_uid += 1;
        assert!(decoded.replay(&evidence, admission.index, &wrong).is_err());
        let mut wrong_source = admission.index;
        wrong_source.sha256[0] ^= 1;
        assert!(
            decoded
                .replay(&evidence, wrong_source, volume.index())
                .is_err()
        );
        let mut wrong = volume.index().clone();
        wrong.root.subdirs[0].files[0].meta.readonly = true;
        assert!(decoded.replay(&evidence, admission.index, &wrong).is_err());
        let mut wrong = volume.index().clone();
        wrong.creator.push_str("-changed");
        assert!(decoded.replay(&evidence, admission.index, &wrong).is_err());
        let mut unrelated = volume.staged_index().clone();
        unrelated.creator.push_str("-changed");
        assert!(
            IndexDebt::capture(
                &evidence,
                admission.index,
                volume.index(),
                &unrelated,
                &digests
            )
            .is_err()
        );
        let mut changed = decoded;
        changed.file.extents[0].start_block += 1;
        assert!(changed.encode(&evidence).is_err());
    }

    #[test]
    fn replacement_debt_replays_the_exact_original_node_and_fresh_uid() {
        let library = SimLibrary::new(1, 2, 1);
        library
            .insert_cartridge(SimCartridge::blank("D00302L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("D00302L8", 0).unwrap();
        let device = library.drive(0);
        mkltfs(&device, &MkltfsOptions::default()).unwrap();
        let reservation = ReservationKey::new(1, 1);
        fence(&device, reservation).unwrap();
        let mut volume = LtfsVolume::mount(&device).unwrap();
        volume.set_reservation_guard(Some(reservation));
        let (mut intent, route, _) = super::super::super::tests::original();
        let path = intent.ltfs_path().unwrap();
        let old = vec![0x19; volume.block_size() as usize];
        volume
            .append_managed_file(&path, &mut &old[..], None, old.len() as u64, 8)
            .unwrap();
        volume.sync_batch().unwrap();
        let original = volume.index().find_file(&path).unwrap().clone();
        let start = volume.body_append_start().unwrap();
        let data = vec![0x3a; start.block_size as usize];
        intent.volume_id = start.index.volume_uuid;
        intent.volume_generation = start.index.generation + 1;
        intent.expected_version = Some(1);
        intent.expected_size = data.len() as u64;
        intent.expected_digest = ContentDigest::Sha256(Sha256::digest(&data).into());
        let admission =
            BodyAppendAdmission::new_deferred(route, Uuid::new_v4(), &start, &intent).unwrap();
        let mut reader = body_layouts::DeferredUploadDigests::new(
            &data[..],
            intent.expected_size,
            intent.expected_digest,
        )
        .unwrap();
        volume
            .append_managed_file(&path, &mut reader, None, intent.expected_size, 8)
            .unwrap();
        let digests = reader.finish().unwrap();
        let prepared =
            crate::managed_catalog::prepare_active_file(&volume, &path, &intent).unwrap();
        let written = admission
            .require_written(&volume, &path, &prepared.receipt)
            .unwrap();
        let (evidence, debt) = IndexDebt::confirm(written, &mut volume, &digests).unwrap();
        let replayed = debt
            .replay(&evidence, admission.index, volume.index())
            .unwrap();
        assert_eq!(replayed, *volume.staged_index());
        assert_eq!(volume.index().find_file(&path).unwrap(), &original);
        let replacement = replayed.find_file(&path).unwrap();
        assert_ne!(replacement.meta.file_uid, original.meta.file_uid);
        assert_ne!(replacement.extents, original.extents);
        assert_eq!(
            DeferredBodySource::from_evidence(&evidence, &debt)
                .unwrap()
                .copy()
                .unwrap()
                .version,
            2
        );
        let mut inconsistent =
            IndexDebt::decode(&evidence, &debt.encode(&evidence).unwrap()).unwrap();
        inconsistent.prior_file_uid = None;
        assert!(inconsistent.replay_delta(volume.index()).is_err());
        let mut changed_base = volume.index().clone();
        changed_base.root.files[0].meta.readonly = true;
        assert!(
            debt.replay(&evidence, admission.index, &changed_base)
                .is_err()
        );
    }

    #[test]
    fn oversize_debt_freezes_before_physical_barrier() {
        let library = SimLibrary::new(1, 2, 1);
        library
            .insert_cartridge(SimCartridge::blank("D00003L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("D00003L8", 0).unwrap();
        let device = library.drive(0);
        mkltfs(&device, &MkltfsOptions::default()).unwrap();
        let reservation = ReservationKey::new(1, 1);
        fence(&device, reservation).unwrap();
        let mut volume = LtfsVolume::mount(&device).unwrap();
        volume.set_reservation_guard(Some(reservation));
        let start = volume.body_append_start().unwrap();
        let (mut intent, route, _) = super::super::super::tests::original();
        let data = vec![0x3b; start.block_size as usize];
        intent.volume_id = start.index.volume_uuid;
        intent.volume_generation = start.index.generation + 1;
        intent.expected_size = data.len() as u64;
        intent.expected_digest = ContentDigest::Sha256(Sha256::digest(&data).into());
        let path = intent.ltfs_path().unwrap();
        let admission = BodyAppendAdmission::new(route, Uuid::new_v4(), &start, &intent).unwrap();
        let metadata =
            crate::ltfs::volume::FileMetadata::replacement(vec![crate::ltfs::index::Xattr {
                key: "user.oversize".into(),
                value: "x".repeat(MAX_VALUE_BYTES),
                base64: false,
            }]);
        let mut reader = body_layouts::DeferredUploadDigests::new(
            &data[..],
            intent.expected_size,
            intent.expected_digest,
        )
        .unwrap();
        volume
            .append_managed_file(&path, &mut reader, Some(&metadata), intent.expected_size, 8)
            .unwrap();
        let prepared =
            crate::managed_catalog::prepare_active_file(&volume, &path, &intent).unwrap();
        let written = admission
            .require_written(&volume, &path, &prepared.receipt)
            .unwrap();
        let digests = reader.finish().unwrap();
        assert!(IndexDebt::confirm(written, &mut volume, &digests).is_err());
        assert!(volume.sync_batch().is_err());
        assert_eq!(volume.committed_index_construct(), start.index);
        library.power_cut();
        let cartridge = library.cartridge("D00003L8").unwrap();
        assert!(cartridge.partitions[1].flushed < admission.end_block as usize);
    }

    #[test]
    fn group_metadata_budget_refuses_oversized_member_before_any_media_command() {
        let library = SimLibrary::new(1, 2, 1);
        library
            .insert_cartridge(SimCartridge::blank("D00008L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("D00008L8", 0).unwrap();
        let device = library.drive(0);
        mkltfs(&device, &MkltfsOptions::default()).unwrap();
        let volume = LtfsVolume::mount(&device).unwrap();
        let metadata =
            crate::ltfs::volume::FileMetadata::replacement(vec![crate::ltfs::index::Xattr {
                key: "oversized".into(),
                value: "x".repeat(MAX_VALUE_BYTES),
                base64: false,
            }]);
        let before = device.command_log().len();
        assert!(PreparedDeferredMember::require_budget(&volume, "/normal", None, 1 << 20).is_ok());
        assert!(
            PreparedDeferredMember::require_budget(&volume, "/large", Some(&metadata), 1 << 20)
                .is_err()
        );
        assert_eq!(device.command_log().len(), before);
    }

    #[test]
    fn ordered_debt_group_replays_original_receipts_and_directory_mutations() {
        let library = SimLibrary::new(1, 2, 1);
        library
            .insert_cartridge(SimCartridge::blank("D00007L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("D00007L8", 0).unwrap();
        let device = library.drive(0);
        mkltfs(&device, &MkltfsOptions::default()).unwrap();
        let reservation = ReservationKey::new(1, 1);
        fence(&device, reservation).unwrap();
        let mut volume = LtfsVolume::mount(&device).unwrap();
        volume.set_reservation_guard(Some(reservation));
        let mut start = volume.body_append_start().unwrap();
        let batch = Uuid::new_v4();
        let (mut intent, route, _) = super::super::super::tests::original();
        intent.volume_id = start.index.volume_uuid;
        intent.volume_generation = start.index.generation + 1;
        let mut members = Vec::new();
        let mut base = volume.index().clone();
        for (name, pattern, records) in [("first", 0x12, 2), ("second", 0x34, 3)] {
            let data = vec![pattern; start.block_size as usize * records];
            intent.file_id = Uuid::new_v4();
            intent.operation_id = Uuid::new_v4();
            intent.name = name.as_bytes().to_vec();
            intent.expected_size = data.len() as u64;
            intent.expected_digest = ContentDigest::Sha256(Sha256::digest(&data).into());
            let path = intent.ltfs_path().unwrap();
            let admission =
                BodyAppendAdmission::new_deferred_group(route, batch, &start, &intent).unwrap();
            let mut reader = body_layouts::DeferredUploadDigests::new(
                &data[..],
                intent.expected_size,
                intent.expected_digest,
            )
            .unwrap();
            volume
                .append_managed_file(&path, &mut reader, None, intent.expected_size, 8)
                .unwrap();
            let digests = reader.finish().unwrap();
            let prepared =
                crate::managed_catalog::prepare_active_file(&volume, &path, &intent).unwrap();
            admission
                .require_written(&volume, &path, &prepared.receipt)
                .unwrap();
            let evidence = DurableBodyEvidence {
                admission,
                receipt: prepared.receipt,
            };
            let debt = IndexDebt::capture(
                &evidence,
                start.index.into(),
                &base,
                volume.staged_index(),
                &digests,
            )
            .unwrap();
            base = volume.staged_index().clone();
            start.block = evidence.admission.end_block;
            members.push((evidence, debt));
        }
        volume
            .persist_original_body_append(reservation, start.block)
            .unwrap();
        drop(volume);
        library.power_cut();
        let takeover = ReservationKey::new(2, 1);
        fence(&device, takeover).unwrap();
        let mut volume = LtfsVolume::mount_for_deferred_recovery(&device, takeover).unwrap();
        let ordered = members
            .iter()
            .map(|(proof, debt)| (proof, debt))
            .collect::<Vec<_>>();
        let reversed = [ordered[1], ordered[0]];
        assert!(recover_ordered_members(&reversed, &mut volume).is_err());
        assert!(recover_ordered_members(&[ordered[0], ordered[0]], &mut volume).is_err());
        let plan = recover_ordered_members(&ordered, &mut volume).unwrap();
        assert_eq!(plan.working, base);
        assert_eq!(plan.bodies.len(), 2);
        assert_ne!(
            plan.source_proof,
            DeferredBodySource::from_evidence(ordered[0].0, ordered[0].1)
                .unwrap()
                .proof
        );
        volume.restore_deferred_body(plan).unwrap();
        assert_eq!(volume.staged_index(), &base);
    }

    #[test]
    fn ordered_body_recovery_requires_complete_tail_and_each_member_digest() {
        use crate::scsi::cdb::opcode;
        for case in 0..8 {
            let library = SimLibrary::new(1, 2, 1);
            library
                .insert_cartridge(SimCartridge::blank("D00006L8", 8 << 30), 0)
                .unwrap();
            library.load_into_drive("D00006L8", 0).unwrap();
            let device = library.drive(0);
            device.fixture_set_execution_guard(Some((4, 3)));
            mkltfs(&device, &MkltfsOptions::default()).unwrap();
            let reservation = ReservationKey::new(1, 1);
            fence(&device, reservation).unwrap();
            let mut volume = LtfsVolume::mount(&device).unwrap();
            volume.set_reservation_guard(Some(reservation));
            let start = volume.body_append_start().unwrap();
            let mut bodies = Vec::new();
            for (path, pattern, records) in [("/first", 0x12, 2), ("/second", 0x34, 3)] {
                let data = vec![pattern; start.block_size as usize * records];
                volume.append_bytes(path, &data).unwrap();
                let extent = volume.staged_index().find_file(path).unwrap().extents[0].clone();
                bodies.push((extent, Sha256::digest(&data).into()));
            }
            let end_block = volume.append_position();
            let working = volume.staged_index().clone();
            let after_view = view_fingerprint(&working).unwrap();
            volume
                .persist_original_body_append(reservation, end_block)
                .unwrap();
            drop(volume);
            library.power_cut();
            let takeover = ReservationKey::new(2, 1);
            fence(&device, takeover).unwrap();
            let mut volume = LtfsVolume::mount_for_deferred_recovery(&device, takeover).unwrap();
            match case {
                1 => bodies[1].0.start_block += 1,
                2 => bodies[1].0.start_block -= 1,
                3 => bodies[1].1 = [0x56; 32],
                4 => bodies.swap(0, 1),
                5 => {
                    bodies.pop();
                }
                _ => {}
            }
            if matches!(case, 6 | 7) {
                device.inject(crate::scsi::onboarding_test_fixture::Fault {
                    opcode: opcode::READ_6,
                    action: if case == 6 {
                        crate::scsi::onboarding_test_fixture::FaultAction::InvalidateMediumEvidence
                    } else {
                        crate::scsi::onboarding_test_fixture::FaultAction::InvalidateGuardedLane
                    },
                    after: 2,
                    remaining: 1,
                });
            }
            let before = device.command_log().len();
            let result = volume.restore_deferred_body(DeferredBodyRecovery {
                physical_base: start.index.into(),
                working,
                bodies,
                end_block,
                source_proof: [0x89; 32],
                after_view,
            });
            let log = device.command_log();
            let commands = &log[before..];
            assert!(!commands.contains(&opcode::WRITE_6));
            if case == 0 {
                assert!(result.is_ok(), "{result:?}");
                assert_eq!(
                    commands
                        .iter()
                        .filter(|&&cmd| cmd == opcode::READ_6)
                        .count(),
                    5
                );
                assert_eq!(
                    commands
                        .iter()
                        .filter(|&&cmd| cmd == opcode::WRITE_FILEMARKS_6)
                        .count(),
                    1
                );
                assert_eq!(
                    volume.staged_index().find_file("/first").unwrap().length,
                    2 * u64::from(start.block_size)
                );
                assert_eq!(
                    volume.staged_index().find_file("/second").unwrap().length,
                    3 * u64::from(start.block_size)
                );
            } else {
                assert!(result.is_err());
                assert!(!commands.contains(&opcode::WRITE_FILEMARKS_6));
                if !matches!(case, 3 | 6 | 7) {
                    assert!(!commands.contains(&opcode::READ_6));
                    assert!(!commands.contains(&opcode::LOCATE_16));
                }
                assert!(volume.append_bytes("/forbidden", b"bad").is_err());
                assert!(volume.unmount().is_err());
            }
        }
    }

    #[test]
    fn power_cut_recovery_reuses_exact_original_body_and_writes_full_checkpoint() {
        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Case {
            Success,
            ReadFault,
            ExtraTail,
            LongRecord,
            BadPlan,
            BadPrepare,
            ChangedView,
            VcrUa,
            VciUa,
            MountUa,
            IpLag,
            IpLagLane,
        }
        for case in [
            Case::Success,
            Case::ReadFault,
            Case::ExtraTail,
            Case::LongRecord,
            Case::BadPlan,
            Case::BadPrepare,
            Case::ChangedView,
            Case::VcrUa,
            Case::VciUa,
            Case::MountUa,
            Case::IpLag,
            Case::IpLagLane,
        ] {
            let library = SimLibrary::new(1, 2, 1);
            library
                .insert_cartridge(SimCartridge::blank("D00004L8", 8 << 30), 0)
                .unwrap();
            library.load_into_drive("D00004L8", 0).unwrap();
            let device = library.drive(0);
            if case == Case::IpLagLane {
                device.fixture_set_execution_guard(Some((4, 3)));
            }
            mkltfs(&device, &MkltfsOptions::default()).unwrap();
            let reservation = ReservationKey::new(1, 1);
            fence(&device, reservation).unwrap();
            let mut volume = LtfsVolume::mount(&device).unwrap();
            volume.set_reservation_guard(Some(reservation));
            let start = volume.body_append_start().unwrap();
            let (mut intent, route, _) = super::super::super::tests::original();
            let data = vec![0x5a; 8 << 20];
            intent.parent_path = b"/recovered/objects".to_vec();
            intent.volume_id = start.index.volume_uuid;
            intent.volume_generation = start.index.generation + 1;
            intent.expected_size = data.len() as u64;
            intent.expected_digest = ContentDigest::Sha256(Sha256::digest(&data).into());
            let path = intent.ltfs_path().unwrap();
            let admission =
                BodyAppendAdmission::new(route, Uuid::new_v4(), &start, &intent).unwrap();
            let mut reader = body_layouts::DeferredUploadDigests::new(
                &data[..],
                intent.expected_size,
                intent.expected_digest,
            )
            .unwrap();
            volume
                .append_managed_file(&path, &mut reader, None, intent.expected_size, 8)
                .unwrap();
            let digests = reader.finish().unwrap();
            let prepared =
                crate::managed_catalog::prepare_active_file(&volume, &path, &intent).unwrap();
            let written = admission
                .require_written(&volume, &path, &prepared.receipt)
                .unwrap();
            let (evidence, debt) = IndexDebt::confirm(written, &mut volume, &digests).unwrap();
            let proof = evidence.encode();
            let debt_bytes = debt.encode(&evidence).unwrap();
            drop(volume);
            library.power_cut();
            // A different current device holder must reconstruct the original
            // proof and logical directory from immutable recorded bytes.
            let takeover = ReservationKey::new(2, 1);
            fence(&device, takeover).unwrap();
            if case == Case::ExtraTail {
                let drive = crate::tape::commands::TapeDrive::new(&device);
                drive.locate_eod(1).unwrap();
                assert_eq!(
                    drive
                        .write_block(&vec![0x7f; start.block_size as usize])
                        .unwrap(),
                    start.block_size as usize
                );
                drive.write_filemark(0).unwrap();
            }
            if case == Case::LongRecord {
                assert!(library.with_cartridge_mut("D00004L8", |cart| {
                    let crate::scsi::onboarding_test_fixture::LogicalObject::Record(bytes) =
                        &mut cart.partitions[1].objects[admission.start_block as usize]
                    else {
                        panic!("expected original data record")
                    };
                    bytes.extend_from_slice(&[0x7f; 16]);
                }));
            }
            if case == Case::MountUa {
                device.inject(Fault {
                    opcode: crate::scsi::cdb::opcode::LOCATE_16,
                    action: FaultAction::CheckCondition {
                        sense_key: 6,
                        asc: 0x29,
                        ascq: 0,
                    },
                    after: 0,
                    remaining: 1,
                });
                assert!(LtfsVolume::mount_for_deferred_recovery(&device, takeover).is_err());
                let volume = LtfsVolume::mount(&device).unwrap();
                assert_eq!(volume.committed_index_construct(), start.index);
                continue;
            }
            let mut volume = LtfsVolume::mount_for_deferred_recovery(&device, takeover).unwrap();
            assert_eq!(volume.committed_index_construct(), start.index);
            let evidence = DurableBodyEvidence::decode(&intent, &proof).unwrap();
            let debt = IndexDebt::decode(&evidence, &debt_bytes).unwrap();
            let recovered = debt.recovery_input(&evidence, &mut volume).unwrap();
            if case == Case::ReadFault {
                device.inject(Fault {
                    opcode: crate::scsi::cdb::opcode::READ_6,
                    action: FaultAction::CheckCondition {
                        sense_key: 3,
                        asc: 0x11,
                        ascq: 0,
                    },
                    after: 0,
                    remaining: 1,
                });
            }
            if matches!(case, Case::ReadFault | Case::ExtraTail | Case::LongRecord) {
                assert!(volume.restore_deferred_body(recovered).is_err());
                assert_eq!(volume.committed_index_construct(), start.index);
                assert!(volume.append_bytes("/must-not-write", b"bad").is_err());
                assert!(
                    volume
                        .close_tail(crate::ltfs::volume::TailPolicy::Discard)
                        .is_err()
                );
                assert!(volume.unmount().is_err());
                continue;
            }
            volume.restore_deferred_body(recovered).unwrap();
            assert!(!volume.writable());
            assert!(volume.append_bytes("/must-not-write", b"bad").is_err());
            assert!(volume.sync().is_err());
            assert!(volume.sync_batch().is_err());
            assert!(volume.commit().is_err());
            assert!(volume.commit_incremental().is_err());
            assert!(
                volume
                    .close_tail(crate::ltfs::volume::TailPolicy::Discard)
                    .is_err()
            );
            if matches!(case, Case::BadPrepare | Case::ChangedView) {
                if case == Case::ChangedView {
                    volume.fixture_corrupt_deferred_working_view();
                }
                let time = if case == Case::BadPrepare {
                    "invalid"
                } else {
                    "2026-12-16T00:00:00.000000000Z"
                };
                assert!(
                    volume
                        .prepare_deferred_full_checkpoint(time.into())
                        .is_err()
                );
                assert!(
                    volume
                        .prepare_deferred_full_checkpoint("2026-12-16T00:00:00.000000000Z".into())
                        .is_err()
                );
                assert!(volume.unmount().is_err());
                let volume = LtfsVolume::mount(&device).unwrap();
                assert_eq!(volume.committed_index_construct(), start.index);
                assert_eq!(volume.recovery().dp.eod, admission.end_block);
                continue;
            }
            assert_eq!(volume.committed_index_construct(), start.index);
            assert_eq!(volume.staged_index().find_file(&path).unwrap(), &debt.file);
            let mut plan = volume
                .prepare_deferred_full_checkpoint("2026-12-16T00:00:00.000000000Z".into())
                .unwrap();
            if case == Case::BadPlan {
                plan.fixture_corrupt_dp();
                assert!(
                    volume
                        .fixture_commit_prepared_deferred_checkpoint(&plan)
                        .is_err()
                );
                drop(volume);
                library.power_cut();
                let volume = LtfsVolume::mount(&device).unwrap();
                assert_eq!(volume.committed_index_construct(), start.index);
                assert_eq!(volume.recovery().dp.eod, admission.end_block);
                continue;
            }
            if matches!(case, Case::IpLag | Case::IpLagLane) {
                device.inject(Fault {
                    opcode: crate::scsi::cdb::opcode::LOCATE_16,
                    action: FaultAction::CheckCondition {
                        sense_key: 3,
                        asc: 0x11,
                        ascq: 0,
                    },
                    after: 1,
                    remaining: 1,
                });
                let error = volume
                    .fixture_commit_prepared_deferred_checkpoint(&plan)
                    .unwrap_err();
                assert!(
                    matches!(error, crate::error::TapeError::CommitFailed { ref stage, .. } if stage == "index_partition")
                );
                assert!(volume.unmount().is_err());
                let before = library.cartridge("D00004L8").unwrap();
                let mut volume =
                    LtfsVolume::mount_for_deferred_recovery(&device, takeover).unwrap();
                let recorded = crate::managed_catalog::RecordedDeferredCheckpoint::fixture(
                    plan.description().clone(),
                    takeover,
                );
                if case == Case::IpLagLane {
                    use crate::scsi::cdb::opcode;
                    device.inject(Fault {
                        opcode: opcode::READ_6,
                        action: FaultAction::InvalidateGuardedLane,
                        after: 2,
                        remaining: 1,
                    });
                    let before_commands = device.command_log().len();
                    assert!(
                        volume
                            .recover_completed_deferred_checkpoint(&recorded)
                            .is_err()
                    );
                    assert!(device.command_log()[before_commands..].iter().all(
                        |command| !matches!(
                            *command,
                            opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE
                        )
                    ));
                    drop(volume);
                    let replacement = library.drive(0);
                    replacement.fixture_set_execution_guard(Some((4, 3)));
                    let mut recovered =
                        LtfsVolume::mount_for_deferred_recovery(&replacement, takeover).unwrap();
                    assert_eq!(
                        recovered
                            .recover_completed_deferred_checkpoint(&recorded)
                            .unwrap()
                            .description(),
                        plan.description()
                    );
                    assert_eq!(
                        library.cartridge("D00004L8").unwrap().partitions[1].objects,
                        before.partitions[1].objects
                    );
                    continue;
                }
                let receipt = volume
                    .recover_completed_deferred_checkpoint(&recorded)
                    .unwrap();
                assert_eq!(receipt.description(), plan.description());
                assert_eq!(receipt.file_count(), 1);
                assert_eq!(
                    library.cartridge("D00004L8").unwrap().partitions[1].objects,
                    before.partitions[1].objects
                );
                assert!(!volume.writable());
                let settled = crate::managed_catalog::SettledDeferredCheckpoint::fixture(
                    plan.description().clone(),
                    takeover,
                );
                volume.finish_deferred_checkpoint(&settled).unwrap();
                assert!(volume.writable());
                continue;
            }
            if matches!(case, Case::VcrUa | Case::VciUa) {
                let opcode = if case == Case::VcrUa {
                    crate::scsi::cdb::opcode::READ_ATTRIBUTE
                } else {
                    crate::scsi::cdb::opcode::WRITE_ATTRIBUTE
                };
                let before = library.cartridge("D00004L8").unwrap();
                device.inject(Fault {
                    opcode,
                    action: FaultAction::CheckCondition {
                        sense_key: 6,
                        asc: 0x29,
                        ascq: 0,
                    },
                    after: 0,
                    remaining: 1,
                });
                let error = volume
                    .fixture_commit_prepared_deferred_checkpoint(&plan)
                    .unwrap_err();
                assert!(
                    matches!(error, crate::error::TapeError::CommitFailed { ref stage, .. } if stage == "vci")
                );
                assert!(!volume.writable());
                assert_eq!(volume.committed_index_construct(), start.index);
                let after = library.cartridge("D00004L8").unwrap();
                for partition in [0, 1] {
                    let key = (partition, crate::ltfs::mam::ATTR_VCI);
                    assert_eq!(after.mam.get(&key), before.mam.get(&key));
                }
                assert!(volume.unmount().is_err());
                let before = library.cartridge("D00004L8").unwrap();
                let mut recovered =
                    LtfsVolume::mount_for_deferred_recovery(&device, takeover).unwrap();
                assert_eq!(recovered.committed_index_construct(), plan.dp);
                let recorded = crate::managed_catalog::RecordedDeferredCheckpoint::fixture(
                    plan.description().clone(),
                    takeover,
                );
                let receipt = recovered
                    .recover_completed_deferred_checkpoint(&recorded)
                    .unwrap();
                assert_eq!(receipt.description(), plan.description());
                assert_eq!(
                    library.cartridge("D00004L8").unwrap().partitions[1].objects,
                    before.partitions[1].objects
                );
                assert!(!recovered.writable());
                let settled = crate::managed_catalog::SettledDeferredCheckpoint::fixture(
                    plan.description().clone(),
                    takeover,
                );
                recovered.finish_deferred_checkpoint(&settled).unwrap();
                assert!(recovered.writable());
                continue;
            }
            volume
                .fixture_commit_prepared_deferred_checkpoint(&plan)
                .unwrap();
            assert_eq!(volume.committed_index_construct(), plan.dp);
            assert_eq!(volume.index().generation, start.index.generation + 1);
            assert!(!volume.index().incremental);
            assert!(!volume.needs_checkpoint());
            assert!(volume.commit().is_err());
            assert!(volume.sync_batch().is_err());
            assert!(volume.unmount().is_err());
            library.power_cut();
            let mut volume = LtfsVolume::mount_for_deferred_recovery(&device, takeover).unwrap();
            assert!(!volume.writable());
            assert!(volume.append_bytes("/must-not-write", b"bad").is_err());
            assert!(volume.sync().is_err());
            assert_eq!(volume.index().find_file(&path).unwrap(), &debt.file);
            assert_eq!(volume.index().generation, start.index.generation + 1);
            assert!(!volume.needs_checkpoint());
            assert_eq!(
                volume
                    .recovery()
                    .ip
                    .last_index
                    .as_ref()
                    .unwrap()
                    .construct_sha256,
                plan.ip_sha256
            );
            let mut actual = Vec::new();
            assert_eq!(
                volume.read_file_to_writer(&path, &mut actual).unwrap(),
                intent.expected_size
            );
            assert_eq!(actual, data);
            // A matching readable pair is insufficient when the recovery barrier fails.
            device.inject(Fault {
                opcode: crate::scsi::cdb::opcode::WRITE_FILEMARKS_6,
                action: FaultAction::CheckCondition {
                    sense_key: 3,
                    asc: 0x0c,
                    ascq: 0,
                },
                after: 0,
                remaining: 1,
            });
            assert!(
                volume
                    .fixture_verify_deferred_full_checkpoint(plan.description(), takeover)
                    .is_err()
            );
            assert!(!volume.writable());
            let recorded = crate::managed_catalog::RecordedDeferredCheckpoint::fixture(
                plan.description().clone(),
                takeover,
            );
            let mut ordinary = LtfsVolume::mount(&device).unwrap();
            ordinary.set_reservation_guard(Some(takeover));
            assert!(
                ordinary
                    .recover_completed_deferred_checkpoint(&recorded)
                    .is_err()
            );
            drop(ordinary);
            volume = LtfsVolume::mount_for_deferred_recovery(&device, takeover).unwrap();
            let receipt = volume
                .fixture_verify_deferred_full_checkpoint(plan.description(), takeover)
                .unwrap();
            assert_eq!(receipt.description(), plan.description());
            assert_eq!(receipt.file_count(), 1);
            assert!(!volume.writable());
            let settled = crate::managed_catalog::SettledDeferredCheckpoint::fixture(
                plan.description().clone(),
                takeover,
            );
            volume.finish_deferred_checkpoint(&settled).unwrap();
            assert!(volume.writable());
            assert!(volume.into_session().is_some());
        }
    }
}
