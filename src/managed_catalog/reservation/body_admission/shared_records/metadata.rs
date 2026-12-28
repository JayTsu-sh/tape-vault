//! Immutable per-member upload attributes sealed by the original shared reservation.
use super::*;
use crate::ltfs::index::FileNode;
use crate::ltfs::index::{XATTR_MD5, XATTR_SHA256};
use crate::ltfs::volume::FileMetadata;

fn corrupt() -> CatalogError {
    CatalogError::Corrupt("共享原成员属性证明不同")
}

pub(crate) struct SharedMetadata {
    plan: [u8; 32],
    pages: Vec<Vec<u8>>,
}

impl SharedMetadata {
    pub(super) fn defaults(plan: &SharedRecordPlan) -> Self {
        Self {
            plan: plan.fingerprint(),
            pages: vec![vec![0; 8]; plan.members().len()],
        }
    }

    pub(super) fn fingerprint(&self) -> [u8; 32] {
        let mut hash = Sha256::new()
            .chain_update(b"tape-rs/shared-original-metadata/1")
            .chain_update(self.plan)
            .chain_update((self.pages.len() as u64).to_be_bytes());
        for page in &self.pages {
            hash.update((page.len() as u64).to_be_bytes());
            hash.update(Sha256::digest(page));
        }
        hash.finalize().into()
    }

    pub(super) fn require_plan(&self, plan: &SharedRecordPlan) -> Result<()> {
        if self.plan != plan.fingerprint() || self.pages.len() != plan.members().len() {
            return Err(corrupt());
        }
        Ok(())
    }

    pub(super) fn attributes(&self, plan: &SharedRecordPlan) -> Result<Vec<Option<FileMetadata>>> {
        self.require_plan(plan)?;
        self.pages
            .iter()
            .zip(plan.members())
            .map(|(page, member)| {
                s3_upload::decode_shared_metadata_page(page, &member.intent().request())
            })
            .collect()
    }

    pub(super) async fn capture_at(tr: &Transaction, plan: &SharedRecordPlan) -> Result<Self> {
        let mut pages = Vec::with_capacity(plan.members().len());
        for member in plan.members() {
            pages.push(s3_upload::shared_metadata_page_at(tr, &member.intent().request()).await?);
        }
        Ok(Self {
            plan: plan.fingerprint(),
            pages,
        })
    }

    pub(super) async fn require_source_at(
        &self,
        tr: &Transaction,
        plan: &SharedRecordPlan,
    ) -> Result<()> {
        self.require_plan(plan)?;
        if Self::capture_at(tr, plan).await?.pages != self.pages {
            return Err(CatalogError::Invalid("共享原 S3 属性已变化"));
        }
        Ok(())
    }

    fn key(pending: &DeferredSharedReservation, ordinal: usize) -> Vec<u8> {
        let mut key = pending.phase_key(b"metadata-member/");
        key.push(ordinal as u8);
        key
    }

    pub(super) async fn require_absent_at(
        tr: &Transaction,
        pending: &DeferredSharedReservation,
    ) -> Result<()> {
        if !read_page(tr, &pending.phase_key(b"metadata-member/"), None, 1, false)
            .await?
            .items
            .is_empty()
        {
            return Err(corrupt());
        }
        Ok(())
    }

    pub(super) async fn load_at(
        tr: &Transaction,
        pending: &DeferredSharedReservation,
    ) -> Result<Self> {
        let page = read_page(
            tr,
            &pending.phase_key(b"metadata-member/"),
            None,
            MAX_DEFERRED_GROUP_FILES,
            false,
        )
        .await?;
        if page.next.is_some() || page.items.len() != pending.plan().members().len() {
            return Err(corrupt());
        }
        let mut pages = Vec::with_capacity(page.items.len());
        for (ordinal, (key, raw)) in page.items.into_iter().enumerate() {
            if key != Self::key(pending, ordinal) {
                return Err(corrupt());
            }
            s3_upload::decode_shared_metadata_page(
                &raw,
                &pending.plan().members()[ordinal].intent().request(),
            )?;
            pages.push(raw);
        }
        let metadata = Self {
            plan: pending.plan().fingerprint(),
            pages,
        };
        if metadata.fingerprint() != pending.1 {
            return Err(corrupt());
        }
        Ok(metadata)
    }

    pub(super) fn store_at(&self, tr: &Transaction, pending: &DeferredSharedReservation) {
        for (ordinal, page) in self.pages.iter().enumerate() {
            tr.set(&Self::key(pending, ordinal), page);
        }
    }

    pub(super) fn clear_at(&self, tr: &Transaction, pending: &DeferredSharedReservation) {
        for ordinal in 0..self.pages.len() {
            tr.clear(&Self::key(pending, ordinal));
        }
    }

    /// Bounds and validates a projected node before consuming any body.
    pub(super) fn preflight(&self, plan: &SharedRecordPlan) -> Result<()> {
        let metadata = self.attributes(plan)?;
        for (member, attributes) in plan.members().iter().zip(metadata) {
            let Some(attributes) = attributes else {
                continue;
            };
            for time in [
                &attributes.meta.creation_time,
                &attributes.meta.change_time,
                &attributes.meta.modify_time,
                &attributes.meta.access_time,
                &attributes.meta.backup_time,
            ] {
                crate::ltfs::index::MetadataChange {
                    modify_time: Some(time.clone()),
                    ..Default::default()
                }
                .validate()
                .map_err(|_| CatalogError::Invalid("共享原 S3 文件时间无效"))?;
            }
            let mut node = FileNode {
                name: member
                    .intent()
                    .ltfs_path()?
                    .rsplit('/')
                    .next()
                    .ok_or_else(corrupt)?
                    .to_owned(),
                length: member.intent().expected_size,
                meta: attributes.meta,
                xattrs: attributes.xattrs,
                extents: member.extents().to_vec(),
                ..Default::default()
            };
            node.meta.file_uid = u64::MAX;
            node.xattrs
                .retain(|x| x.key != XATTR_SHA256 && x.key != XATTR_MD5);
            node.set_xattr(XATTR_MD5, &"0".repeat(32));
            node.set_xattr(XATTR_SHA256, &"0".repeat(64));
            NodeAttributes::from_file(&node)?;
            // Leave ample room for the bounded debt envelope and digests.
            if serde_json::to_vec(&node).map_err(|_| corrupt())?.len()
                > deferred_debt::MAX_MEMBER_BYTES - 1024
            {
                return Err(CatalogError::Invalid("共享原 S3 属性超过目录预算"));
            }
        }
        Ok(())
    }
}

impl ManagedCatalog {
    /// Capture exact source rows at one read version, before opening any body.
    pub(crate) async fn prepare_shared_metadata(
        &self,
        plan: &SharedRecordPlan,
    ) -> Result<SharedMetadata> {
        let tr = self.db.create_trx()?;
        let first = plan.members()[0].intent();
        if routing::require_expected_active_namespace(&tr, &first.library_serial, Some(plan.route))
            .await?
            != first.namespace
        {
            return Err(CatalogError::OwnerFenced);
        }
        let metadata = SharedMetadata::capture_at(&tr, plan).await?;
        metadata.preflight(plan)?;
        Ok(metadata)
    }
}
