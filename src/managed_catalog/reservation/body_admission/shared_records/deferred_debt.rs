//! Immutable per-member shared deferred directory changes. Only compiled in
//! the isolated simulator; these records grant no directory publication.
use super::*;
use crate::ltfs::index::{FileNode, LtfsIndex};

pub(super) const MAX_MEMBER_BYTES: usize = 64 << 10;
const MAX_GROUP_BYTES: usize = 4 << 20;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    ordinal: u8,
    original: [u8; 32],
    node: FileNode,
    layout: [u8; 32],
    logical_sha256: [u8; 32],
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u8,
    body: [u8; 32],
    base_view: [u8; 32],
    after_view: [u8; 32],
    members: Vec<[u8; 32]>,
}

pub(in crate::managed_catalog::reservation::body_admission) struct PreparedMember {
    pub(in crate::managed_catalog::reservation::body_admission) intent: ActiveFileIntent,
    pub(in crate::managed_catalog::reservation::body_admission) source: DeferredBodySource,
    pub(in crate::managed_catalog::reservation::body_admission) attributes: NodeAttributes,
    pub(in crate::managed_catalog::reservation::body_admission) digests: Vec<[u8; 32]>,
}

pub(super) struct Debt {
    manifest: Vec<u8>,
    members: Vec<Vec<u8>>,
}

fn corrupt() -> CatalogError {
    CatalogError::Corrupt("延迟共享成员布局或目录欠账不同")
}

fn fingerprint(bytes: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"tape-rs/deferred-shared-debt-member/1")
        .chain_update(bytes)
        .finalize()
        .into()
}

fn view(index: &LtfsIndex) -> Result<[u8; 32]> {
    crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(index).map_err(|_| corrupt())
}

fn row_key(pending: &DeferredSharedReservation, ordinal: usize) -> Vec<u8> {
    let mut key = pending.phase_key(b"debt-member/");
    key.push(ordinal as u8);
    key
}

fn apply_member(
    index: &mut LtfsIndex,
    pending: &DeferredSharedReservation,
    ordinal: usize,
    member: &Member,
) -> Result<()> {
    let plan = pending.plan();
    let intended = plan.members().get(ordinal).ok_or_else(corrupt)?;
    let intent = intended.intent();
    let path = intent.ltfs_path()?;
    let (parent, name) = path.rsplit_once('/').ok_or_else(corrupt)?;
    let uid = index.highest_file_uid.checked_add(1).ok_or_else(corrupt)?;
    let digest = ContentDigest::from_ltfs_xattrs(&member.node.xattrs)?;
    if member.ordinal as usize != ordinal
        || member.original != pending.fingerprint()
        || member.node.meta.file_uid != uid
        || member.node.name != name
        || member.node.symlink.is_some()
        || member.node.length != intent.expected_size
        || member.node.extents != intended.extents()
        || digest != intent.expected_digest
        || digest != ContentDigest::Sha256(member.logical_sha256)
        || body_layouts::shared_deferred_layout_digest(
            plan.index().volume_uuid,
            &member.node,
            plan.partition,
        )? != member.layout
    {
        return Err(corrupt());
    }
    let mut directory = &mut index.root;
    for component in parent.split('/').filter(|part| !part.is_empty()) {
        directory = directory
            .subdirs
            .iter_mut()
            .find(|node| node.name == component)
            .ok_or_else(corrupt)?;
    }
    if directory.files.iter().any(|node| node.name == name)
        || directory.subdirs.iter().any(|node| node.name == name)
    {
        return Err(corrupt());
    }
    directory.files.push(member.node.clone());
    index.highest_file_uid = uid;
    Ok(())
}

impl Debt {
    pub(super) fn capture(
        pending: &DeferredSharedReservation,
        proof: &DeferredSharedBodyProof,
        base: &LtfsIndex,
        staged: &LtfsIndex,
    ) -> Result<Self> {
        let mut replay = base.clone();
        let mut rows = Vec::new();
        for (ordinal, member) in pending.plan().members().iter().enumerate() {
            let intent = member.intent();
            let node = staged
                .find_file(&intent.ltfs_path()?)
                .ok_or_else(corrupt)?
                .clone();
            let ContentDigest::Sha256(logical_sha256) = intent.expected_digest else {
                return Err(corrupt());
            };
            let layout = body_layouts::shared_deferred_layout_digest(
                pending.plan().index().volume_uuid,
                &node,
                pending.plan().partition,
            )?;
            let row = Member {
                ordinal: ordinal as u8,
                original: pending.fingerprint(),
                node,
                layout,
                logical_sha256,
            };
            apply_member(&mut replay, pending, ordinal, &row)?;
            let raw = serde_json::to_vec(&row).map_err(|_| corrupt())?;
            if raw.len() > MAX_MEMBER_BYTES {
                return Err(corrupt());
            }
            rows.push(raw);
        }
        let after_view = view(staged)?;
        if view(&replay)? != after_view
            || rows.iter().map(Vec::len).sum::<usize>() > MAX_GROUP_BYTES
        {
            return Err(corrupt());
        }
        let manifest = Manifest {
            version: 1,
            body: proof.binding(),
            base_view: view(base)?,
            after_view,
            members: rows.iter().map(|row| fingerprint(row)).collect(),
        };
        Ok(Self {
            manifest: serde_json::to_vec(&manifest).map_err(|_| corrupt())?,
            members: rows,
        })
    }

    pub(super) fn require_mixed_issue_time(&self, time: &str) -> Result<()> {
        self.require_metadata(time, &vec![None; self.members.len()])
    }

    /// Reproduce the actual append metadata rules: a new UID and physically
    /// computed hashes override only those fields of the original attributes.
    pub(super) fn require_metadata(
        &self,
        time: &str,
        metadata: &[Option<crate::ltfs::volume::FileMetadata>],
    ) -> Result<()> {
        use crate::ltfs::index::{XATTR_MD5, XATTR_SHA256};
        if self.members.len() != metadata.len() {
            return Err(corrupt());
        }
        for (raw, source) in self.members.iter().zip(metadata) {
            let member: Member = serde_json::from_slice(raw).map_err(|_| corrupt())?;
            let meta = &member.node.meta;
            if let Some(source) = source {
                let expected = crate::ltfs::index::NodeMeta {
                    file_uid: meta.file_uid,
                    ..source.meta.clone()
                };
                if *meta != expected {
                    return Err(corrupt());
                }
            } else if meta.readonly
                || [
                    &meta.creation_time,
                    &meta.change_time,
                    &meta.modify_time,
                    &meta.access_time,
                    &meta.backup_time,
                ]
                .iter()
                .any(|value| value.as_str() != time)
            {
                return Err(corrupt());
            }
            let content_attr = |attr: &&crate::ltfs::index::Xattr| {
                attr.key != XATTR_MD5 && attr.key != XATTR_SHA256
            };
            let actual = member.node.xattrs.iter().filter(content_attr);
            let expected = source
                .as_ref()
                .into_iter()
                .flat_map(|m| m.xattrs.iter())
                .filter(content_attr);
            if !actual.eq(expected) {
                return Err(corrupt());
            }
        }
        Ok(())
    }

    pub(super) fn fingerprint(&self) -> [u8; 32] {
        Sha256::digest(&self.manifest).into()
    }

    pub(super) async fn require_absent_at(
        tr: &Transaction,
        pending: &DeferredSharedReservation,
    ) -> Result<()> {
        if tr.get(&pending.phase_key(b"debt/"), false).await?.is_some()
            || !read_page(tr, &pending.phase_key(b"debt-member/"), None, 1, false)
                .await?
                .items
                .is_empty()
        {
            return Err(corrupt());
        }
        Ok(())
    }

    pub(super) async fn store_at(
        &self,
        tr: &Transaction,
        pending: &DeferredSharedReservation,
    ) -> Result<()> {
        Self::require_absent_at(tr, pending).await?;
        let key = pending.phase_key(b"debt/");
        for (ordinal, value) in self.members.iter().enumerate() {
            let key = row_key(pending, ordinal);
            if tr.get(&key, false).await?.is_some() {
                return Err(corrupt());
            }
            tr.set(&key, value);
        }
        tr.set(&key, &self.manifest);
        Ok(())
    }

    pub(super) async fn load_at(
        tr: &Transaction,
        pending: &DeferredSharedReservation,
        proof: &DeferredSharedBodyProof,
    ) -> Result<Self> {
        let raw = tr
            .get(&pending.phase_key(b"debt/"), false)
            .await?
            .ok_or_else(corrupt)?;
        let manifest: Manifest = serde_json::from_slice(&raw).map_err(|_| corrupt())?;
        if manifest.version != 1
            || manifest.body != proof.binding()
            || proof.debt != <[u8; 32]>::from(Sha256::digest(&raw))
            || manifest.members.len() != pending.plan().members().len()
            || serde_json::to_vec(&manifest).map_err(|_| corrupt())? != raw.as_ref()
        {
            return Err(corrupt());
        }
        let page = read_page(
            tr,
            &pending.phase_key(b"debt-member/"),
            None,
            MAX_DEFERRED_GROUP_FILES,
            false,
        )
        .await?;
        if page.next.is_some() || page.items.len() != manifest.members.len() {
            return Err(corrupt());
        }
        let mut members = Vec::new();
        for (ordinal, (key, raw)) in page.items.into_iter().enumerate() {
            if key != row_key(pending, ordinal)
                || raw.len() > MAX_MEMBER_BYTES
                || fingerprint(&raw) != manifest.members[ordinal]
            {
                return Err(corrupt());
            }
            let member: Member = serde_json::from_slice(&raw).map_err(|_| corrupt())?;
            if member.ordinal as usize != ordinal
                || member.original != pending.fingerprint()
                || serde_json::to_vec(&member).map_err(|_| corrupt())? != raw
            {
                return Err(corrupt());
            }
            members.push(raw);
        }
        if members.iter().map(Vec::len).sum::<usize>() > MAX_GROUP_BYTES {
            return Err(corrupt());
        }
        Ok(Self {
            manifest: raw.to_vec(),
            members,
        })
    }

    pub(super) fn prepared_members(
        &self,
        pending: &DeferredSharedReservation,
        proof: &DeferredSharedBodyProof,
    ) -> Result<Vec<PreparedMember>> {
        let mut prepared = Vec::with_capacity(self.members.len());
        for (ordinal, raw) in self.members.iter().enumerate() {
            let member: Member = serde_json::from_slice(raw).map_err(|_| corrupt())?;
            let intended = pending.plan().members().get(ordinal).ok_or_else(corrupt)?;
            let intent = intended.intent();
            let path = intent.ltfs_path()?;
            let file =
                crate::managed_catalog::physical::prepare_file_node(&path, intent, &member.node)?;
            if member.node.extents != intended.extents()
                || member.logical_sha256
                    != match intent.expected_digest {
                        ContentDigest::Sha256(sha) => sha,
                        _ => return Err(corrupt()),
                    }
                || body_layouts::shared_deferred_layout_digest(
                    intent.volume_id,
                    &member.node,
                    pending.plan().partition,
                )? != member.layout
            {
                return Err(corrupt());
            }
            let digests = if intent.expected_size == 0 {
                Vec::new()
            } else {
                vec![member.logical_sha256]
            };
            let source = DeferredBodySource {
                shared_deferred: true,
                receipt: file.receipt,
                inherited_copy: None,
                baseline: pending.plan().index(),
                path,
                block_size: BATCH_RECORD_BYTES as u32,
                partition: pending.plan().partition,
                extents: member.node.extents,
                proof: Sha256::new()
                    .chain_update(b"tape-rs/deferred-shared-member-source/1")
                    .chain_update(proof.encode())
                    .chain_update(fingerprint(raw))
                    .chain_update([ordinal as u8])
                    .finalize()
                    .into(),
                digest_pages: body_layouts::deferred_digest_page_fingerprints(
                    intent.expected_size,
                    &digests,
                ),
            };
            prepared.push(PreparedMember {
                intent: intent.clone(),
                source,
                attributes: file.attributes,
                digests,
            });
        }
        Ok(prepared)
    }

    pub(super) fn group_bounds(&self) -> Result<(u64, u64, usize)> {
        let first: Member = serde_json::from_slice(self.members.first().ok_or_else(corrupt)?)
            .map_err(|_| corrupt())?;
        let last: Member = serde_json::from_slice(self.members.last().ok_or_else(corrupt)?)
            .map_err(|_| corrupt())?;
        let before = first
            .node
            .meta
            .file_uid
            .checked_sub(1)
            .ok_or_else(corrupt)?;
        Ok((
            before,
            last.node.meta.file_uid,
            self.manifest.len() + self.members.iter().map(Vec::len).sum::<usize>(),
        ))
    }

    pub(super) fn base_view(&self) -> Result<[u8; 32]> {
        let manifest: Manifest = serde_json::from_slice(&self.manifest).map_err(|_| corrupt())?;
        Ok(manifest.base_view)
    }

    pub(super) fn after_view(&self) -> Result<[u8; 32]> {
        let manifest: Manifest = serde_json::from_slice(&self.manifest).map_err(|_| corrupt())?;
        Ok(manifest.after_view)
    }

    pub(super) fn replay(
        &self,
        pending: &DeferredSharedReservation,
        base: &LtfsIndex,
    ) -> Result<LtfsIndex> {
        let manifest: Manifest = serde_json::from_slice(&self.manifest).map_err(|_| corrupt())?;
        if view(base)? != manifest.base_view {
            return Err(corrupt());
        }
        let mut replay = base.clone();
        for (ordinal, raw) in self.members.iter().enumerate() {
            let member: Member = serde_json::from_slice(raw).map_err(|_| corrupt())?;
            apply_member(&mut replay, pending, ordinal, &member)?;
        }
        if view(&replay)? != manifest.after_view {
            return Err(corrupt());
        }
        Ok(replay)
    }
}
