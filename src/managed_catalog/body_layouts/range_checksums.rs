use super::*;
use futures_util::{StreamExt, stream};
use std::io::Read;

pub(crate) const RANGE_CHUNK_BYTES: u64 = 2 << 20;
const DIGESTS_PER_PAGE: usize = CHUNK_BYTES / 32;
// Keep the atomic metadata publication well below the transaction byte limit.
const MAX_DIGESTS: usize = (1 << 20) / 32;
const RANGE_CHECKSUM_SUBTYPE: u8 = 9;
const UPLOAD_DIGEST_TAG: u8 = 1;

/// Hashes the same bytes consumed by the LTFS writer, independently of how
/// reads from the spool split those bytes into physical records.
pub(crate) struct UploadChunkDigests<R> {
    inner: R,
    length: u64,
    offset: u64,
    hash: Option<Sha256>,
    digests: Vec<[u8; 32]>,
}

impl<R: Read> UploadChunkDigests<R> {
    pub(crate) fn new(inner: R, length: u64, digest: ContentDigest) -> Self {
        let count = length.div_ceil(RANGE_CHUNK_BYTES);
        let enabled =
            count != 0 && count <= MAX_DIGESTS as u64 && matches!(digest, ContentDigest::Sha256(_));
        Self {
            inner,
            length,
            offset: 0,
            hash: enabled.then(Sha256::new),
            digests: Vec::new(),
        }
    }

    pub(crate) fn finish(self) -> Result<Vec<[u8; 32]>> {
        if self.hash.is_some() && self.offset != self.length {
            return Err(CatalogError::Invalid("写入分块摘要长度不符"));
        }
        Ok(self.digests)
    }
}

impl<R: Read> Read for UploadChunkDigests<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let len = self.inner.read(buffer)?;
        if let Some(hash) = self.hash.as_mut() {
            if len as u64 > self.length - self.offset {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "上传正文超过原长度",
                ));
            }
            let mut data = &buffer[..len];
            while !data.is_empty() {
                let left = RANGE_CHUNK_BYTES - self.offset % RANGE_CHUNK_BYTES;
                let count = data.len().min(left as usize);
                hash.update(&data[..count]);
                self.offset += count as u64;
                if self.offset == self.length || self.offset.is_multiple_of(RANGE_CHUNK_BYTES) {
                    self.digests.push(std::mem::take(hash).finalize().into());
                }
                data = &data[count..];
            }
        }
        Ok(len)
    }
}

fn upload_digest_key(
    namespace: Uuid,
    identity: (Uuid, Uuid, u64, u64),
    length: u64,
    digest: ContentDigest,
    page: u32,
) -> Option<Vec<u8>> {
    let ContentDigest::Sha256(sha) = digest else {
        return None;
    };
    let (volume, scan, generation, uid) = identity;
    let mut key = namespace_prefix(namespace);
    key.extend_from_slice(&[RANGE_CHECKSUM_SUBTYPE, UPLOAD_DIGEST_TAG]);
    key.extend_from_slice(volume.as_bytes());
    key.extend_from_slice(scan.as_bytes());
    key.extend_from_slice(&generation.to_be_bytes());
    key.extend_from_slice(&uid.to_be_bytes());
    key.extend_from_slice(&length.to_be_bytes());
    key.extend_from_slice(&sha);
    key.extend_from_slice(&page.to_be_bytes());
    Some(key)
}

pub(super) fn binding_digest_key(binding: &CopyLayoutBinding, page: u32) -> Option<Vec<u8>> {
    upload_digest_key(
        binding.namespace,
        (
            binding.source.volume_uuid,
            binding.scan,
            binding.source.generation,
            binding.body_uid,
        ),
        binding.length,
        binding.content_digest,
        page,
    )
}

pub(in crate::managed_catalog) async fn store_upload_digests_at(
    tr: &Transaction,
    receipt: &CommitReceipt,
    digests: &[[u8; 32]],
) -> Result<()> {
    let count = receipt.size.div_ceil(RANGE_CHUNK_BYTES);
    if count as usize != digests.len() || count > MAX_DIGESTS as u64 {
        return Err(CatalogError::Invalid("上传分块摘要未覆盖原文件"));
    }
    let mut pages = stream::iter(digests.chunks(DIGESTS_PER_PAGE).enumerate())
        .map(|(page, hashes)| async move {
            let key = upload_digest_key(
                receipt.namespace,
                (
                    receipt.volume_id,
                    receipt.volume_scan_id,
                    receipt.volume_generation,
                    receipt.ltfs_file_uid,
                ),
                receipt.size,
                receipt.content_digest,
                page as u32,
            )
            .ok_or(CatalogError::Invalid("上传分块摘要缺少整对象 SHA-256"))?;
            let saved = tr.get(&key, false).await?;
            Ok::<_, CatalogError>((key, hashes.as_flattened(), saved))
        })
        .buffered(CHUNKS_PER_TRANSACTION);
    let mut missing = Vec::new();
    while let Some(page) = pages.next().await {
        let (key, bytes, saved) = page?;
        if let Some(saved) = saved {
            if saved.as_ref() != bytes {
                return Err(CatalogError::Corrupt("上传分块摘要重试改变原值"));
            }
        } else {
            missing.push((key, bytes));
        }
    }
    // Domain errors can be returned through a successful FDB transaction
    // wrapper. Validate every existing page before staging any missing page.
    for (key, bytes) in missing {
        tr.set(&key, bytes);
    }
    Ok(())
}

pub(crate) struct RangeChecksumBuilder {
    record_bytes: u64,
    length: u64,
    offset: u64,
    hash: Sha256,
    digests: Vec<[u8; 32]>,
}

impl RangeChecksumBuilder {
    pub(crate) fn new(plan: &VerifiedPhysicalPlan) -> Option<Self> {
        let length = plan.length();
        let record_bytes = u64::from(plan.block_size());
        let count = usize::try_from(length.div_ceil(RANGE_CHUNK_BYTES)).ok()?;
        if count == 0
            || count > MAX_DIGESTS
            || record_bytes == 0
            || !RANGE_CHUNK_BYTES.is_multiple_of(record_bytes)
        {
            return None;
        }
        let mut extents = plan.extents();
        let extent = extents.next()?.ok()?;
        if extent.byte_offset != 0 || extent.byte_count != length || extents.next().is_some() {
            return None;
        }
        Some(Self {
            record_bytes,
            length,
            offset: 0,
            hash: Sha256::new(),
            digests: Vec::with_capacity(count),
        })
    }

    pub(crate) fn record(&mut self, data: &[u8]) -> bool {
        let size = data.len() as u64;
        let remaining = self.length - self.offset;
        if size == 0
            || size > remaining
            || (size != remaining && !size.is_multiple_of(self.record_bytes))
        {
            return false;
        }
        for record in data.chunks(self.record_bytes as usize) {
            self.hash.update(record);
            self.offset += record.len() as u64;
            if self.offset == self.length || self.offset.is_multiple_of(RANGE_CHUNK_BYTES) {
                self.digests
                    .push(std::mem::take(&mut self.hash).finalize().into());
            }
        }
        true
    }
}

pub(crate) struct RangeChecksums {
    pub(crate) first_offset: u64,
    pub(crate) digests: Vec<[u8; 32]>,
}

pub(super) fn range_key(binding: &CopyLayoutBinding, page: u32) -> Result<Vec<u8>> {
    let mut out = namespace_prefix(binding.namespace);
    out.push(RANGE_CHECKSUM_SUBTYPE);
    out.extend_from_slice(&binding.fingerprint()?);
    out.extend_from_slice(&page.to_be_bytes());
    Ok(out)
}

async fn require_current(tr: &Transaction, binding: &CopyLayoutBinding) -> Result<bool> {
    require_namespace(tr, binding.namespace).await?;
    let head = if let Some((_, receipt, _)) =
        lookup::published_file_receipt_at(tr, binding.namespace, binding.file).await?
    {
        lookup::candidate_head(&receipt)?
    } else {
        let Some(raw) = tr
            .get(&head_key(binding.namespace, binding.file), false)
            .await?
        else {
            return Ok(false);
        };
        decode_head(&raw)?
    };
    Ok(head.version == binding.version
        && head.copy_id == binding.copy
        && head.size == binding.length
        && binding_at(tr, binding.namespace, binding.file, binding.copy)
            .await?
            .as_ref()
            == Some(binding))
}

impl ManagedCatalog {
    pub(crate) async fn require_current_read_copy(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
        binding: &CopyLayoutBinding,
    ) -> Result<()> {
        use foundationdb::options::TransactionOption;
        let tr = self.db.create_trx()?;
        tr.set_option(TransactionOption::Timeout(500))?;
        tr.set_option(TransactionOption::RetryLimit(0))?;
        let ns =
            crate::managed_catalog::drive_ownership::require_at(&tr, serial, route, owner).await?;
        if ns != binding.namespace
            || owner.volume != binding.source.volume_uuid
            || !require_current(&tr, binding).await?
        {
            return Err(CatalogError::OwnerFenced);
        }
        require_copy_not_quarantined_at(&tr, binding).await
    }

    /// The caller has checked the complete original digest and final drive proof.
    pub(crate) async fn record_range_checksums(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        fence: ReadCatalogFence<'_>,
        binding: &CopyLayoutBinding,
        builder: RangeChecksumBuilder,
    ) -> Result<()> {
        if builder.offset != binding.length || builder.length != binding.length {
            return Err(CatalogError::Invalid("范围摘要未覆盖原文件"));
        }
        self.db
            .run(|tr, _| {
                let digests = &builder.digests;
                async move {
                    use foundationdb::options::TransactionOption;
                    tr.set_option(TransactionOption::Timeout(2_000))?;
                    tr.set_option(TransactionOption::RetryLimit(0))?;
                    let result = async {
                        if fence.namespace(&tr, serial, route).await? != binding.namespace {
                            return Err(CatalogError::OwnerFenced);
                        }
                        fence.require_volume(binding.source.volume_uuid)?;
                        if !require_current(&tr, binding).await? {
                            return Ok(());
                        }
                        for (page, hashes) in digests.chunks(DIGESTS_PER_PAGE).enumerate() {
                            let key = range_key(binding, page as u32)?;
                            let bytes: Vec<_> = hashes.iter().flatten().copied().collect();
                            if let Some(current) = tr.get(&key, false).await? {
                                if current.as_ref() != bytes {
                                    return Err(CatalogError::Corrupt("同一副本的范围摘要不同"));
                                }
                            } else {
                                tr.set(&key, &bytes);
                            }
                        }
                        Ok(())
                    }
                    .await;
                    requests::retry_result(result)
                }
            })
            .await??;
        Ok(())
    }

    /// Reject a stale or ineligible physical copy before admitting a cold recall.
    /// The drive repeats the read admission with its own execution authority.
    pub(crate) async fn require_cold_read_layout(
        &self,
        namespace: Uuid,
        file: Uuid,
        head: &FileHead,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let binding = binding_at(&tr, namespace, file, head.copy_id)
            .await?
            .ok_or(CatalogError::MediaUnavailable)?;
        if binding.version != head.version
            || binding.length != head.size
            || binding.content_digest == ContentDigest::Unknown
            || !require_current(&tr, &binding).await?
            || !has_required_copy_at(&tr, namespace, file, head.copy_id).await?
        {
            return Err(CatalogError::MediaUnavailable);
        }
        require_copy_not_quarantined_at(&tr, &binding).await?;
        drop(tr);
        self.verify_body_layout_object(binding.storage(), binding.manifest)
            .await
    }

    /// Snapshot for a pending whole GET. The drive must compare the returned
    /// binding with its own currently authorized resolution before using it.
    pub(crate) async fn prefetch_whole_checksums(
        &self,
        namespace: Uuid,
        file: Uuid,
        head: &crate::managed_catalog::FileHead,
    ) -> Result<Option<(CopyLayoutBinding, RangeChecksums)>> {
        if head.size == 0 || head.size.div_ceil(RANGE_CHUNK_BYTES) > MAX_DIGESTS as u64 {
            return Ok(None);
        }
        let tr = self.db.create_trx()?;
        let Some(binding) = binding_at(&tr, namespace, file, head.copy_id).await? else {
            return Ok(None);
        };
        if binding.version != head.version
            || binding.length != head.size
            || binding.manifest.extents != 1
            || !matches!(binding.content_digest, ContentDigest::Sha256(_))
        {
            return Ok(None);
        }
        let checksums = self.read_range_checksums(&binding, 0, head.size).await?;
        Ok(checksums.map(|checksums| (binding, checksums)))
    }

    pub(crate) async fn read_range_checksums(
        &self,
        binding: &CopyLayoutBinding,
        start: u64,
        end: u64,
    ) -> Result<Option<RangeChecksums>> {
        if start >= end || end > binding.length {
            return Err(CatalogError::Invalid("正文范围超出原文件"));
        }
        let count = binding.length.div_ceil(RANGE_CHUNK_BYTES);
        if count > MAX_DIGESTS as u64 {
            return Ok(None);
        }
        let first = (start / RANGE_CHUNK_BYTES) as usize;
        let end = end.div_ceil(RANGE_CHUNK_BYTES) as usize;
        let tr = self.db.create_trx()?;
        // Within a single read version fetch a bounded, ordered window of
        // checksum pages. The uploaded page is authoritative when present.
        let pages = first / DIGESTS_PER_PAGE..=(end - 1) / DIGESTS_PER_PAGE;
        let tr = &tr;
        let mut reads = stream::iter(pages)
            .map(|page| async move {
                let uploaded = match binding_digest_key(binding, page as u32) {
                    Some(key) => tr.get(&key, false).await?,
                    None => None,
                };
                let bytes = match uploaded {
                    Some(bytes) => Some(bytes),
                    None => tr.get(&range_key(binding, page as u32)?, false).await?,
                };
                Ok::<_, CatalogError>((page * DIGESTS_PER_PAGE, bytes))
            })
            .buffered(CHUNKS_PER_TRANSACTION);
        // A stale binding wins even if a speculative checksum page fails.
        let (current, mut next) = tokio::join!(require_current(tr, binding), reads.next());
        if !current? {
            return Ok(None);
        }
        let mut digests = Vec::with_capacity(end - first);
        while let Some(result) = next {
            let (offset, Some(bytes)) = result? else {
                return Ok(None);
            };
            if bytes.len() != ((count as usize - offset).min(DIGESTS_PER_PAGE) * 32) {
                return Err(CatalogError::Corrupt("正文范围摘要页长度不符"));
            }
            let from = first.max(offset) - offset;
            let to = end.min(offset + DIGESTS_PER_PAGE) - offset;
            let (hashes, _) = bytes[from * 32..to * 32].as_chunks::<32>();
            digests.extend_from_slice(hashes);
            next = reads.next().await;
        }
        Ok(Some(RangeChecksums {
            first_offset: first as u64 * RANGE_CHUNK_BYTES,
            digests,
        }))
    }
}
