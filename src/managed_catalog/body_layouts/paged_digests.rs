//! Versioned large-upload range proof. A forest of complete binary trees
//! commits to immutable ordered pages. Only one page and the tree peaks are
//! needed while writing; each page is independently verifiable on reads.
use super::*;
use range_checksums::{DIGESTS_PER_PAGE, deferred_page_fingerprint};

const TAG: u8 = 19;

#[derive(Clone)]
pub(in crate::managed_catalog) struct Identity {
    namespace: Uuid,
    volume: Uuid,
    request_epoch: u64,
    operation: Uuid,
    length: u64,
    digest: [u8; 32],
}

impl Identity {
    pub(in crate::managed_catalog) fn original(intent: &ActiveFileIntent) -> Result<Self> {
        let ContentDigest::Sha256(digest) = intent.expected_digest else {
            return Err(CatalogError::Invalid("大对象正文需要原 SHA-256"));
        };
        Ok(Self {
            namespace: intent.namespace,
            volume: intent.volume_id,
            request_epoch: intent.request_epoch,
            operation: intent.operation_id,
            length: intent.expected_size,
            digest,
        })
    }

    fn binding(binding: &CopyLayoutBinding) -> Result<Self> {
        let LayoutProvenance::DeferredBody {
            request_epoch,
            operation,
            ..
        } = binding.provenance
        else {
            return Err(CatalogError::Invalid("大对象正文需要原证明绑定"));
        };
        let ContentDigest::Sha256(digest) = binding.content_digest else {
            return Err(CatalogError::Invalid("大对象正文需要原 SHA-256"));
        };
        Ok(Self {
            namespace: binding.namespace,
            volume: binding.source.volume_uuid,
            request_epoch,
            operation,
            length: binding.length,
            digest,
        })
    }

    fn prefix(&self) -> Vec<u8> {
        let mut key = namespace_prefix(self.namespace);
        key.push(TAG);
        key.extend_from_slice(self.volume.as_bytes());
        key.extend_from_slice(&self.request_epoch.to_be_bytes());
        key.extend_from_slice(self.operation.as_bytes());
        key.extend_from_slice(&self.length.to_be_bytes());
        key.extend_from_slice(&self.digest);
        key
    }

    fn page(&self, page: u32) -> Vec<u8> {
        let mut key = self.prefix();
        key.push(0);
        key.extend_from_slice(&page.to_be_bytes());
        key
    }

    fn node(&self, level: u32, index: u32) -> Vec<u8> {
        let mut key = self.prefix();
        key.push(1);
        key.extend_from_slice(&level.to_be_bytes());
        key.extend_from_slice(&index.to_be_bytes());
        key
    }

    fn leaves(&self) -> u32 {
        page_count(self.length)
    }
}

pub(in crate::managed_catalog) fn page_count(length: u64) -> u32 {
    length
        .div_ceil(range_checksums::RANGE_CHUNK_BYTES)
        .div_ceil(DIGESTS_PER_PAGE as u64) as u32
}

fn parent(left: [u8; 32], right: [u8; 32]) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"tape-rs/deferred-range-tree/1")
        .chain_update(left)
        .chain_update(right)
        .finalize()
        .into()
}

fn corrupt() -> CatalogError {
    CatalogError::Corrupt("大对象原范围摘要页缺失、冲突或顺序无效")
}

async fn immutable(tr: &Transaction, key: &[u8], bytes: &[u8]) -> Result<()> {
    match tr.get(key, false).await? {
        Some(saved) if saved.as_ref() != bytes => Err(corrupt()),
        Some(_) => Ok(()),
        None => {
            tr.set(key, bytes);
            Ok(())
        }
    }
}

/// Ordered Merkle peaks, highest tree first. This representation has at
/// most 32 hashes independently of object size.
#[derive(Clone, Default)]
pub(in crate::managed_catalog) struct Forest {
    next: u32,
    peaks: Vec<[u8; 32]>,
}

impl Forest {
    fn push(&mut self, leaf: [u8; 32]) -> Vec<(u32, u32, [u8; 32])> {
        let mut index = self.next;
        let mut level = 0;
        let mut hash = leaf;
        let mut nodes = vec![(level, index, hash)];
        while index & 1 == 1 {
            hash = parent(self.peaks.pop().expect("preceding complete tree"), hash);
            index >>= 1;
            level += 1;
            nodes.push((level, index, hash));
        }
        self.peaks.push(hash);
        self.next += 1;
        nodes
    }

    pub(in crate::managed_catalog) async fn stage(
        &mut self,
        tr: &Transaction,
        identity: &Identity,
        hashes: &[[u8; 32]],
    ) -> Result<()> {
        let count = identity.length.div_ceil(range_checksums::RANGE_CHUNK_BYTES);
        let offset = u64::from(self.next) * DIGESTS_PER_PAGE as u64;
        if offset >= count || hashes.len() as u64 != (count - offset).min(DIGESTS_PER_PAGE as u64) {
            return Err(corrupt());
        }
        let page = self.next;
        let bytes = hashes.as_flattened();
        let nodes = self.push(deferred_page_fingerprint(page, bytes));
        immutable(tr, &identity.page(page), bytes).await?;
        for (level, index, hash) in nodes {
            immutable(tr, &identity.node(level, index), &hash).await?;
        }
        Ok(())
    }

    pub(in crate::managed_catalog) fn finish(self, identity: &Identity) -> Result<Vec<[u8; 32]>> {
        if self.next != identity.leaves() || self.peaks.len() != self.next.count_ones() as usize {
            return Err(corrupt());
        }
        Ok(self.peaks)
    }
}

fn trees(leaves: u32) -> impl Iterator<Item = (u32, u32)> {
    let mut offset = 0;
    (0..32).rev().filter_map(move |level| {
        if leaves & (1 << level) != 0 {
            let start = offset;
            offset += 1 << level;
            Some((level, start))
        } else {
            None
        }
    })
}

fn binding_peaks(binding: &CopyLayoutBinding) -> Result<&[[u8; 32]]> {
    let LayoutProvenance::DeferredBody {
        ref digest_pages, ..
    } = binding.provenance
    else {
        return Err(corrupt());
    };
    if digest_pages.len() != page_count(binding.length).count_ones() as usize {
        return Err(corrupt());
    }
    Ok(digest_pages)
}

async fn node_at(
    tr: &Transaction,
    identity: &Identity,
    level: u32,
    index: u32,
) -> Result<[u8; 32]> {
    let raw = tr
        .get(&identity.node(level, index), false)
        .await?
        .ok_or_else(corrupt)?;
    raw.as_ref().try_into().map_err(|_| corrupt())
}

pub(super) async fn require_roots_at(
    tr: &Transaction,
    binding: &CopyLayoutBinding,
) -> Result<Vec<[u8; 32]>> {
    let identity = Identity::binding(binding)?;
    let peaks = binding_peaks(binding)?;
    for ((level, offset), expected) in trees(identity.leaves()).zip(peaks) {
        if node_at(tr, &identity, level, offset >> level).await? != *expected {
            return Err(corrupt());
        }
    }
    Ok(peaks.to_vec())
}

pub(super) async fn read_at(
    tr: &Transaction,
    binding: &CopyLayoutBinding,
    page: u32,
) -> Result<Vec<u8>> {
    let identity = Identity::binding(binding)?;
    let peaks = binding_peaks(binding)?;
    let ((height, _), peak) = trees(identity.leaves())
        .zip(peaks)
        .find(|((level, start), _)| page >= *start && page - *start < (1 << level))
        .ok_or_else(corrupt)?;
    let raw = tr
        .get(&identity.page(page), false)
        .await?
        .ok_or_else(corrupt)?;
    let count = binding.length.div_ceil(range_checksums::RANGE_CHUNK_BYTES);
    let offset = u64::from(page) * DIGESTS_PER_PAGE as u64;
    if raw.len() as u64 != (count - offset).min(DIGESTS_PER_PAGE as u64) * 32 {
        return Err(corrupt());
    }
    let mut hash = deferred_page_fingerprint(page, &raw);
    let siblings = futures_util::future::try_join_all(
        (0..height).map(|level| node_at(tr, &identity, level, (page >> level) ^ 1)),
    )
    .await?;
    for (level, sibling) in siblings.into_iter().enumerate() {
        hash = if (page >> level) & 1 == 0 {
            parent(hash, sibling)
        } else {
            parent(sibling, hash)
        };
    }
    if hash != *peak {
        return Err(corrupt());
    }
    Ok(raw.to_vec())
}

/// All pages must exist before publication. Each short transaction verifies
/// its range against the immutable root; the caller rechecks original group
/// admission/publication in the final atomic transaction.
pub(in crate::managed_catalog) async fn verify(
    catalog: &ManagedCatalog,
    binding: &CopyLayoutBinding,
) -> Result<()> {
    const PAGES_PER_TRANSACTION: u32 = 16;
    let identity = Identity::binding(binding)?;
    let count = identity.leaves();
    let digest_count = binding.length.div_ceil(range_checksums::RANGE_CHUNK_BYTES);
    let mut forest = Forest::default();
    for first in (0..count).step_by(PAGES_PER_TRANSACTION as usize) {
        let tr = catalog.db.create_trx()?;
        let end = (first + PAGES_PER_TRANSACTION).min(count);
        // Verify all leaves in logical order and each completed tree node
        // exactly once, in bounded FDB transactions. A missing intermediate
        // node would prevent future independent range verification.
        let reads = (first..end).map(|page| {
            let tr = &tr;
            let key = identity.page(page);
            async move { tr.get(&key, false).await }
        });
        let pages = futures_util::future::try_join_all(reads).await?;
        let mut nodes = Vec::new();
        for (page, raw) in (first..end).zip(pages) {
            let raw = raw.ok_or_else(corrupt)?;
            let offset = u64::from(page) * DIGESTS_PER_PAGE as u64;
            if raw.len() as u64 != (digest_count - offset).min(DIGESTS_PER_PAGE as u64) * 32 {
                return Err(corrupt());
            }
            nodes.extend(forest.push(deferred_page_fingerprint(page, &raw)));
        }
        let checks = nodes.into_iter().map(|(level, index, expected)| {
            let tr = &tr;
            let identity = &identity;
            async move {
                if node_at(tr, identity, level, index).await? != expected {
                    return Err(corrupt());
                }
                Ok(())
            }
        });
        futures_util::future::try_join_all(checks).await?;
    }
    if forest.finish(&identity)? != binding_peaks(binding)? {
        return Err(corrupt());
    }
    Ok(())
}

#[cfg(test)]
pub(in crate::managed_catalog) fn fixture_page_key(
    binding: &CopyLayoutBinding,
    page: u32,
) -> Result<Vec<u8>> {
    Ok(Identity::binding(binding)?.page(page))
}
