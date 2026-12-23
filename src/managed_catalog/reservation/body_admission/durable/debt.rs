//! Replayable directory mutation for one original aligned, new-file append.
//! This record describes directory changes, with no physical index generation
//! or location assigned to them until the actual checkpoint is written.
use super::*;
use crate::ltfs::index::{DirectoryNode, FileNode, LtfsIndex};

const SUBTYPE: u8 = 12;
const DOMAIN: &[u8] = b"tape-rs/deferred-index-debt/2";
const MAX_VALUE_BYTES: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct IndexDebt {
    base_view: [u8; 32],
    digest_root: [u8; 32],
    digest_count: u32,
    pub(super) digest_pages: Vec<[u8; 32]>,
    before_uid: u64,
    after_uid: u64,
    // Complete directory metadata along the exact path, without children.
    parents: Vec<DirectoryNode>,
    file: FileNode,
}

impl IndexDebt {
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

    fn capture(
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
            digest_count: digests.hashes().len() as u32,
            digest_pages: body_layouts::deferred_digest_page_fingerprints(digests.hashes()),
            base_view: view_fingerprint(base)?,
            before_uid: base.highest_file_uid,
            after_uid: staged.highest_file_uid,
            parents,
            file,
        };
        let replayed = debt.replay(evidence, verified, base)?;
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
            || self.file.extents.as_slice()
                != [Extent {
                    partition: evidence.admission.partition,
                    start_block: evidence.admission.start_block,
                    byte_offset: 0,
                    byte_count: intent.expected_size,
                    file_offset: 0,
                }]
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
        self.validate(evidence)?;
        let original = &evidence.admission;
        if verified != original.index
            || base.incremental != verified.incremental
            || view_fingerprint(base)? != self.base_view
            || base.volume_uuid != original.index.volume_uuid
            || base.generation != original.index.generation
            || base.self_location != original.index.location
            || base.highest_file_uid != self.before_uid
            || directory_shell(&base.root) != self.parents[0]
        {
            return Err(CatalogError::Invalid("索引欠账基线或 UID 水位不符"));
        }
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
            .files
            .iter()
            .any(|file| file.name == self.file.name)
            || directory
                .subdirs
                .iter()
                .any(|child| child.name == self.file.name)
        {
            return Err(CatalogError::Invalid("索引欠账目标路径已存在"));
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
        let inserted = evidence.store_at(tr).await?;
        if inserted {
            tr.set(&key, &raw);
            for (key, value) in pages {
                tr.set(&key, &value);
            }
        }
        Ok(inserted)
    }

    fn require_digest_root(
        &self,
        evidence: &DurableBodyEvidence,
        digests: &[[u8; 32]],
    ) -> Result<()> {
        if self.digest_count as usize != digests.len()
            || digest_root(&evidence.receipt, digests)? != self.digest_root
            || body_layouts::deferred_digest_page_fingerprints(digests) != self.digest_pages
        {
            return Err(CatalogError::Corrupt("延迟正文分块摘要与原证明欠账不同"));
        }
        Ok(())
    }

    // Experimental single-member logical publication. The original Q and
    // volume-range claim remain held until a future checkpoint settles them;
    // no second append or ordinary S4 recovery is authorized by this method.
    // The caller must discard the entire transaction on any domain error.
    async fn publish_single_at(
        &self,
        evidence: &DurableBodyEvidence,
        tr: &Transaction,
        attributes: &NodeAttributes,
    ) -> Result<PublishOutcome> {
        let source = DeferredBodySource::from_evidence(evidence, self)?;
        let (initial_binding, _) = body_layouts::CopyLayoutBinding::from_deferred(&source)?;
        let digests = body_layouts::load_deferred_digests_at(tr, &initial_binding).await?;
        self.require_digest_root(evidence, &digests)?;
        let receipt = &source.receipt;
        let intent = &evidence.admission.original;
        let namespace = receipt.namespace;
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
        let op = op_key(namespace, receipt.request_epoch, receipt.operation_id);
        let mut terminal =
            requests::terminal_value(&receipt_fingerprint(receipt), Some(copy.version));
        terminal[0] = 2; // Explicit experimental deferred success; ordinary decoders reject.
        terminal.extend_from_slice(&cancellation_fingerprint(intent));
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
            || s3_upload::parents::for_receipt(tr, receipt)
                .await?
                .is_some()
        {
            return Err(CatalogError::Invalid(
                "实验延迟正文发布要求原单文件及现有逻辑父目录",
            ));
        }
        control::tape_import::require_app_pool_readable(tr, namespace, placement.pool_id).await?;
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
        let published = tr.get(&source.publication_key(), false).await?;
        if let Some(published) = published {
            if published.as_ref() != source.publication_value()? {
                return Err(CatalogError::Corrupt("延迟正文原发布记录不同"));
            }
            for (key, expected) in logical_rows {
                if tr.get(key, false).await?.as_deref() != Some(expected) {
                    return Err(CatalogError::Corrupt("延迟正文原发布逻辑记录缺失或不同"));
                }
            }
            let terminal_saved = tr.get(&op, false).await?.ok_or(CatalogError::Incomplete)?;
            if terminal_saved.as_ref() != terminal {
                return Err(CatalogError::Corrupt("延迟正文原请求成功回执不同"));
            }
            let binding = body_layouts::binding_at(tr, namespace, receipt.file_id, receipt.copy_id)
                .await?
                .ok_or(CatalogError::Incomplete)?;
            if !binding.matches_deferred(&source)?
                || !body_layouts::has_required_copy_at(
                    tr,
                    namespace,
                    receipt.file_id,
                    receipt.copy_id,
                )
                .await?
            {
                return Err(CatalogError::Corrupt("延迟正文原发布布局缺失或不同"));
            }
            body_layouts::require_deferred_digests_at(tr, &binding, &digests).await?;
            let len = attributes.bytes().ok_or(CatalogError::Incomplete)?.len();
            upload_receipts::require_at(
                tr,
                receipt,
                &placement.barcode,
                AttributeManifest {
                    digest: attributes.digest(),
                    len: len as u32,
                    chunks: len.div_ceil(CHUNK_SIZE) as u16,
                },
            )
            .await?;
            return Ok(PublishOutcome::AlreadyApplied(copy.version));
        }
        if evidence.store_at(tr).await? {
            return Err(CatalogError::Corrupt("延迟正文发布前缺少原持久化证明配对"));
        }
        let (saved, permit) = matching_at(tr, receipt)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if saved != *intent || !parent_matches_at(tr, intent).await? {
            return Err(CatalogError::Corrupt("延迟正文原预约或父目录不同"));
        }
        let parent = tr
            .get(&node_key(namespace, receipt.parent), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if decode_node(&parent)?.kind != NodeKind::Directory {
            return Err(CatalogError::Invalid("延迟正文逻辑父目录不存在"));
        }
        for (key, _) in &logical_rows {
            if tr.get(key, false).await?.is_some() {
                return Ok(PublishOutcome::OperationConflict);
            }
        }
        for key in [
            active_batch::path_claim_key_for(namespace, receipt.parent, &receipt.name),
            active_batch::file_claim_key_for(namespace, receipt.file_id),
            op.clone(),
        ] {
            if tr.get(&key, false).await?.is_some() {
                return Ok(PublishOutcome::OperationConflict);
            }
        }
        attribute_objects::require_attributes(tr, namespace, Some(attributes)).await?;
        let original_receipt =
            upload_receipts::prepare_at(tr, receipt, permit, &placement.barcode, attributes, false)
                .await?
                .ok_or(CatalogError::Incomplete)?;
        let binding = body_layouts::stage_deferred_layout_at(tr, &source).await?;
        body_layouts::require_deferred_digests_at(tr, &binding, &digests).await?;
        source.register_publication_at(tr).await?;
        original_receipt.apply(tr);
        for (key, value) in logical_rows {
            tr.set(key, value);
        }
        tr.set(&op, &terminal);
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
        value.push(2);
        value.extend_from_slice(&payload);
        Ok(value)
    }

    fn decode(evidence: &DurableBodyEvidence, value: &[u8]) -> Result<Self> {
        let corrupt = || CatalogError::Corrupt("索引欠账记录无效");
        if !(34..=MAX_VALUE_BYTES).contains(&value.len()) || value[32] != 2 {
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
    if digests.len() as u64 != receipt.size.div_ceil(body_layouts::RANGE_CHUNK_BYTES)
        || digests.is_empty()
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
fn view_fingerprint(index: &LtfsIndex) -> Result<[u8; 32]> {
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

impl ManagedCatalog {
    // Experimental only: caller has already obtained and registered original
    // durability proof and debt. Commit errors are returned so the same
    // intent can retry; a domain failure never commits a staged transaction.
    async fn publish_registered_deferred_body(
        &self,
        intent: &ActiveFileIntent,
    ) -> Result<PublishOutcome> {
        let tr = self.db.create_trx()?;
        let (evidence, debt) = IndexDebt::load_at(&tr, intent)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let attributes = NodeAttributes::from_file(&debt.file)?;
        drop(tr);
        self.upload_attributes(intent.namespace, &attributes)
            .await?;
        let tr = self.db.create_trx()?;
        let (current_evidence, current_debt) = IndexDebt::load_at(&tr, intent)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if current_evidence.encode() != evidence.encode() || current_debt != debt {
            return Err(CatalogError::Corrupt("延迟正文发布前原证明或欠账改变"));
        }
        let outcome = debt.publish_single_at(&evidence, &tr, &attributes).await?;
        if matches!(
            outcome,
            PublishOutcome::Applied(_) | PublishOutcome::AlreadyApplied(_)
        ) {
            tr.commit().await.map_err(foundationdb::FdbError::from)?;
        }
        Ok(outcome)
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
        let contents = vec![0x42; intent.expected_size as usize];
        let mut reader = body_layouts::DeferredUploadDigests::new(
            &contents[..],
            intent.expected_size,
            intent.expected_digest,
        )?;
        std::io::copy(&mut reader, &mut std::io::sink())
            .map_err(|_| CatalogError::Invalid("合成正文摘要失败"))?;
        let digests = reader.finish()?;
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
        let key = body_layouts::fixture_range_key(&binding, 0)?;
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
        tr.clear(&body_layouts::fixture_range_key(&binding, 0)?);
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
        let bytes = debt.encode(&evidence).unwrap();
        assert_ne!(key_for(&intent), evidence.key());
        let decoded = IndexDebt::decode(&evidence, &bytes).unwrap();
        let replayed = decoded
            .replay(&evidence, admission.index, volume.index())
            .unwrap();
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
}
