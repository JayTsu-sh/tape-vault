use super::*;
use futures_util::{StreamExt, stream};
use std::io::Read;

pub(crate) const RANGE_CHUNK_BYTES: u64 = 2 << 20;
pub(super) const DIGESTS_PER_PAGE: usize = CHUNK_BYTES / 32;
// Keep the atomic metadata publication well below the transaction byte limit.
const MAX_DIGESTS: usize = (1 << 20) / 32;
pub(crate) const MAX_UPLOAD_DIGEST_BYTES: u64 = MAX_DIGESTS as u64 * RANGE_CHUNK_BYTES;
/// Physical admission retains the short-format position proof limit.
pub(crate) const MAX_DEFERRED_UPLOAD_BYTES: u64 =
    u32::MAX as u64 * crate::tape::commands::BATCH_RECORD_BYTES as u64;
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
        let enabled = count <= MAX_DIGESTS as u64 && matches!(digest, ContentDigest::Sha256(_));
        Self {
            inner,
            length,
            offset: 0,
            hash: enabled.then(Sha256::new),
            digests: Vec::new(),
        }
    }

    pub(crate) fn length(&self) -> u64 {
        self.length
    }

    pub(crate) fn finish(self) -> Result<Vec<[u8; 32]>> {
        if self.hash.is_some() && self.offset != self.length {
            return Err(CatalogError::Invalid("写入分块摘要长度不符"));
        }
        Ok(self.digests)
    }

    /// The admitted first record can already occupy the destination of
    /// the first WRITE. Hash it in place without a second read or copy.
    pub(crate) fn observe(&mut self, mut data: &[u8]) -> std::io::Result<()> {
        if let Some(hash) = self.hash.as_mut() {
            if data.len() as u64 > self.length - self.offset {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "上传正文超过原长度",
                ));
            }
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
        Ok(())
    }
}

impl<R: Read> Read for UploadChunkDigests<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let len = self.inner.read(buffer)?;
        self.observe(&buffer[..len])?;
        Ok(len)
    }
}

pub(super) fn deferred_page_fingerprint(page: u32, bytes: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"tape-rs/deferred-range-page/1")
        .chain_update(page.to_be_bytes())
        .chain_update(bytes)
        .finalize()
        .into()
}

pub(in crate::managed_catalog) fn deferred_digest_page_count(size: u64) -> Option<usize> {
    let count = size.div_ceil(RANGE_CHUNK_BYTES);
    if size > MAX_DEFERRED_UPLOAD_BYTES {
        return None;
    }
    if size > MAX_UPLOAD_DIGEST_BYTES {
        let pages = count.div_ceil(DIGESTS_PER_PAGE as u64);
        return Some(pages.count_ones() as usize);
    }
    Some((count as usize).div_ceil(DIGESTS_PER_PAGE))
}

#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) fn deferred_digest_page_fingerprints(
    size: u64,
    hashes: &[[u8; 32]],
) -> Vec<[u8; 32]> {
    if size > MAX_UPLOAD_DIGEST_BYTES {
        return hashes.to_vec();
    }
    hashes
        .chunks(DIGESTS_PER_PAGE)
        .enumerate()
        .map(|(page, hashes)| deferred_page_fingerprint(page as u32, hashes.as_flattened()))
        .collect()
}

fn require_deferred_page(binding: &CopyLayoutBinding, page: u32, bytes: &[u8]) -> Result<()> {
    if let LayoutProvenance::DeferredBody { digest_pages, .. } = &binding.provenance {
        if digest_pages.get(page as usize) != Some(&deferred_page_fingerprint(page, bytes)) {
            return Err(CatalogError::Corrupt("延迟正文范围摘要页与原证明不同"));
        }
    }
    Ok(())
}

#[cfg(feature = "fdb")]
pub(crate) struct VerifiedDeferredDigests {
    size: u64,
    whole: [u8; 32],
    hashes: Vec<[u8; 32]>,
    pub(in crate::managed_catalog) segment_seal: Option<[u8; 32]>,
}

#[cfg(feature = "fdb")]
impl VerifiedDeferredDigests {
    #[cfg(test)]
    pub(in crate::managed_catalog) fn fixture_paged(
        size: u64,
        whole: [u8; 32],
        peaks: Vec<[u8; 32]>,
    ) -> Self {
        Self {
            size,
            whole,
            hashes: peaks,
            segment_seal: None,
        }
    }
    pub(crate) fn size(&self) -> u64 {
        self.size
    }
    pub(crate) fn whole(&self) -> [u8; 32] {
        self.whole
    }
    pub(crate) fn hashes(&self) -> &[[u8; 32]] {
        &self.hashes
    }
}

/// The experimental write consumes the same stream used for the actual tape
/// append. The independent whole SHA ties every range digest to that body.
#[cfg(feature = "fdb")]
pub(crate) struct DeferredUploadDigests<R> {
    chunks: UploadChunkDigests<R>,
    whole: Sha256,
    expected: [u8; 32],
    pub(in crate::managed_catalog) segment_seal: Option<[u8; 32]>,
    pub(in crate::managed_catalog) paged_peaks: Option<Vec<[u8; 32]>>,
}

#[cfg(feature = "fdb")]
impl<R: Read> DeferredUploadDigests<R> {
    pub(crate) fn new(reader: R, size: u64, digest: ContentDigest) -> Result<Self> {
        let ContentDigest::Sha256(expected) = digest else {
            return Err(CatalogError::Invalid("延迟正文要求整文件 SHA-256"));
        };
        if size > MAX_DEFERRED_UPLOAD_BYTES {
            return Err(CatalogError::Invalid("延迟正文分块摘要超出原预算"));
        }
        let mut chunks = UploadChunkDigests::new(reader, size, digest);
        if size > MAX_UPLOAD_DIGEST_BYTES {
            chunks.hash = Some(Sha256::new());
        }
        Ok(Self {
            chunks,
            whole: Sha256::new(),
            expected,
            segment_seal: None,
            paged_peaks: None,
        })
    }
    pub(in crate::managed_catalog) fn observe(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.chunks.observe(data)?;
        self.whole.update(data);
        Ok(())
    }

    pub(in crate::managed_catalog) fn starts_at(&self, size: u64, digest: ContentDigest) -> bool {
        self.chunks.offset == 0
            && self.chunks.length == size
            && digest == ContentDigest::Sha256(self.expected)
    }

    /// The full chunk hash is already finalized by UploadChunkDigests. Between
    /// chunk boundaries, finalize a copy of its in-progress SHA state only.
    pub(in crate::managed_catalog) fn chunk_prefix(&self) -> [u8; 32] {
        if self.chunks.offset == self.chunks.length
            || self.chunks.offset.is_multiple_of(RANGE_CHUNK_BYTES)
        {
            *self.chunks.digests.last().expect("complete upload chunk")
        } else {
            self.chunks
                .hash
                .as_ref()
                .expect("deferred SHA enabled")
                .clone()
                .finalize()
                .into()
        }
    }

    /// Transfer one complete logical digest page to the original segment
    /// worker. The reader retains no consumed pages on the large path.
    pub(in crate::managed_catalog) fn take_paged_hashes(
        &mut self,
        final_page: bool,
    ) -> Option<Vec<[u8; 32]>> {
        if self.chunks.length <= MAX_UPLOAD_DIGEST_BYTES || self.chunks.digests.is_empty() {
            return None;
        }
        if final_page || self.chunks.digests.len() == DIGESTS_PER_PAGE {
            return Some(std::mem::take(&mut self.chunks.digests));
        }
        None
    }

    pub(crate) fn finish(self) -> Result<VerifiedDeferredDigests> {
        let size = self.chunks.length;
        let mut hashes = self.chunks.finish()?;
        let expected_count = if size > MAX_UPLOAD_DIGEST_BYTES {
            if !hashes.is_empty() {
                return Err(CatalogError::Incomplete);
            }
            hashes = self.paged_peaks.ok_or(CatalogError::Incomplete)?;
            deferred_digest_page_count(size).ok_or(CatalogError::Incomplete)?
        } else {
            size.div_ceil(RANGE_CHUNK_BYTES) as usize
        };
        if <[u8; 32]>::from(self.whole.finalize()) != self.expected
            || hashes.len() != expected_count
        {
            return Err(CatalogError::Invalid("延迟正文分块摘要与原实际内容不同"));
        }
        Ok(VerifiedDeferredDigests {
            size,
            whole: self.expected,
            hashes,
            segment_seal: self.segment_seal,
        })
    }
}

#[cfg(feature = "fdb")]
impl<R: Read> Read for DeferredUploadDigests<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let len = self.chunks.read(buffer)?;
        self.whole.update(&buffer[..len]);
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
    // A deferred source has no physical index generation. Its upload digests
    // are keyed by the full LB3 proof-bearing binding via range_key instead.
    if matches!(binding.provenance, LayoutProvenance::DeferredBody { .. }) {
        return None;
    }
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
    store_digest_pages_at(tr, receipt.size, digests, false, |page| {
        upload_digest_key(
            receipt.namespace,
            (
                receipt.volume_id,
                receipt.volume_scan_id,
                receipt.volume_generation,
                receipt.ltfs_file_uid,
            ),
            receipt.size,
            receipt.content_digest,
            page,
        )
        .ok_or(CatalogError::Invalid("上传分块摘要缺少整对象 SHA-256"))
    })
    .await
}

#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) async fn require_deferred_digests_at(
    tr: &Transaction,
    binding: &CopyLayoutBinding,
    digests: &[[u8; 32]],
) -> Result<()> {
    if !matches!(binding.provenance, LayoutProvenance::DeferredBody { .. }) {
        return Err(CatalogError::Invalid("延迟正文摘要要求原正文证明布局"));
    }
    if binding.length > MAX_UPLOAD_DIGEST_BYTES {
        if super::paged_digests::require_roots_at(tr, binding).await? != digests {
            return Err(CatalogError::Incomplete);
        }
        return Ok(());
    }
    store_digest_pages_at(tr, binding.length, digests, true, |page| {
        range_key(binding, page)
    })
    .await
}

#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) async fn load_deferred_digests_at(
    tr: &Transaction,
    binding: &CopyLayoutBinding,
) -> Result<Vec<[u8; 32]>> {
    if !matches!(binding.provenance, LayoutProvenance::DeferredBody { .. }) {
        return Err(CatalogError::Invalid("延迟正文摘要要求原正文证明布局"));
    }
    if binding.length > MAX_UPLOAD_DIGEST_BYTES {
        return super::paged_digests::require_roots_at(tr, binding).await;
    }
    let count = binding.length.div_ceil(RANGE_CHUNK_BYTES) as usize;
    if count > MAX_DIGESTS {
        return Err(CatalogError::Invalid("延迟正文摘要页数超出预算"));
    }
    let mut hashes = Vec::with_capacity(count);
    for page in 0..count.div_ceil(DIGESTS_PER_PAGE) {
        let raw = tr
            .get(&range_key(binding, page as u32)?, false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let expected = (count - page * DIGESTS_PER_PAGE).min(DIGESTS_PER_PAGE) * 32;
        if raw.len() != expected {
            return Err(CatalogError::Corrupt("延迟正文原摘要页长度不同"));
        }
        require_deferred_page(binding, page as u32, &raw)?;
        let (chunk, _) = raw.as_chunks::<32>();
        hashes.extend_from_slice(chunk);
    }
    Ok(hashes)
}

#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) async fn prepare_deferred_digest_registration_at(
    tr: &Transaction,
    binding: &CopyLayoutBinding,
    digests: &[[u8; 32]],
    existing: bool,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    if existing || binding.length > MAX_UPLOAD_DIGEST_BYTES {
        require_deferred_digests_at(tr, binding, digests).await?;
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    for (page, hashes) in digests.chunks(DIGESTS_PER_PAGE).enumerate() {
        let key = range_key(binding, page as u32)?;
        if tr.get(&key, false).await?.is_some() {
            return Err(CatalogError::Corrupt("延迟正文原摘要存在但原证明登记缺失"));
        }
        rows.push((key, hashes.as_flattened().to_vec()));
    }
    Ok(rows)
}

async fn store_digest_pages_at(
    tr: &Transaction,
    size: u64,
    digests: &[[u8; 32]],
    require_existing: bool,
    key_for: impl Fn(u32) -> Result<Vec<u8>>,
) -> Result<()> {
    let count = size.div_ceil(RANGE_CHUNK_BYTES);
    if count as usize != digests.len() || count > MAX_DIGESTS as u64 {
        return Err(CatalogError::Invalid("上传分块摘要未覆盖原文件"));
    }
    let key_for = &key_for;
    let mut pages = stream::iter(digests.chunks(DIGESTS_PER_PAGE).enumerate())
        .map(|(page, hashes)| async move {
            let key = key_for(page as u32)?;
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
            if require_existing {
                return Err(CatalogError::Corrupt("延迟正文原发布摘要页缺失"));
            }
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

pub(in crate::managed_catalog) fn range_key(
    binding: &CopyLayoutBinding,
    page: u32,
) -> Result<Vec<u8>> {
    let mut out = namespace_prefix(binding.namespace);
    out.push(RANGE_CHECKSUM_SUBTYPE);
    out.extend_from_slice(&binding.fingerprint()?);
    out.extend_from_slice(&page.to_be_bytes());
    Ok(out)
}

async fn require_current(tr: &Transaction, binding: &CopyLayoutBinding) -> Result<bool> {
    require_namespace(tr, binding.namespace).await?;
    let published = lookup::published_file_receipt_at(tr, binding.namespace, binding.file).await;
    #[cfg(test)]
    if matches!(&published, Err(CatalogError::Incomplete)) {
        if let Some(reference) = reservation::directory_overlay::typed::file_reference_at(
            tr,
            binding.namespace,
            binding.file,
        )
        .await?
        {
            reservation::directory_overlay::typed::require_binding_at(tr, reference, binding)
                .await?;
            return Ok(true);
        }
    }
    let head = if let Some((_, receipt, _)) = published? {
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
    let current = head.version == binding.version
        && head.copy_id == binding.copy
        && head.size == binding.length
        && binding_at(tr, binding.namespace, binding.file, binding.copy)
            .await?
            .as_ref()
            == Some(binding);
    #[cfg(feature = "fdb")]
    if current && matches!(binding.provenance, LayoutProvenance::DeferredBody { .. }) {
        let raw = tr
            .get(
                &copy_key(binding.namespace, binding.file, binding.copy),
                false,
            )
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let copy = decode_copy(&raw)?;
        let (_, source, _) = lookup::deferred_serving_source_at(
            tr,
            binding.namespace,
            binding.file,
            binding.copy,
            &copy,
        )
        .await?;
        return Ok(binding.matches_deferred(&source)?
            && has_required_copy_at(tr, binding.namespace, binding.file, binding.copy).await?);
    }
    Ok(current)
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
                        #[cfg(feature = "fdb")]
                        if matches!(binding.provenance, LayoutProvenance::DeferredBody { .. }) {
                            return require_deferred_digests_at(&tr, binding, digests).await;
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
        let binding = binding_at(&tr, namespace, file, head.copy_id).await?;
        #[cfg(test)]
        if binding.is_none() {
            if let Some(reference) =
                reservation::directory_overlay::typed::file_reference_at(&tr, namespace, file)
                    .await?
            {
                // A cold recall only selects an eligible volume. The loaded
                // drive must independently prove owner, copy and media again.
                // Authenticate the staged layout, registered digests and
                // complete original group at this one read version.
                require_namespace(&tr, namespace).await?;
                let member = reservation::directory_overlay::typed::read_member_at(&tr, reference)
                    .await?
                    .ok_or(CatalogError::MediaUnavailable)?;
                if !matches!(&member.metadata, ResolvedPath::File { id, head: actual, .. }
                    if *id == file && actual == head)
                    || member.binding.content_digest == ContentDigest::Unknown
                {
                    return Err(CatalogError::MediaUnavailable);
                }
                return require_copy_not_quarantined_at(&tr, &member.binding).await;
            }
        }
        let binding = binding.ok_or(CatalogError::MediaUnavailable)?;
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
        #[cfg(feature = "fdb")]
        if binding.length > MAX_UPLOAD_DIGEST_BYTES
            && matches!(binding.provenance, LayoutProvenance::DeferredBody { .. })
        {
            let first = start / RANGE_CHUNK_BYTES;
            let end = end.div_ceil(RANGE_CHUNK_BYTES);
            if end - first > MAX_DIGESTS as u64 {
                return Ok(None);
            }
            let tr = self.db.create_trx()?;
            if !require_current(&tr, binding).await? {
                return Ok(None);
            }
            let mut digests = Vec::with_capacity((end - first) as usize);
            let pages =
                (first as usize / DIGESTS_PER_PAGE)..=((end - 1) as usize / DIGESTS_PER_PAGE);
            let tr = &tr;
            let mut reads = stream::iter(pages)
                .map(|page| async move {
                    let bytes = super::paged_digests::read_at(tr, binding, page as u32).await?;
                    Ok::<_, CatalogError>((page, bytes))
                })
                .buffered(CHUNKS_PER_TRANSACTION);
            while let Some(result) = reads.next().await {
                let (page, bytes) = result?;
                let offset = page as u64 * DIGESTS_PER_PAGE as u64;
                let from = (first.max(offset) - offset) as usize;
                let to = (end.min(offset + DIGESTS_PER_PAGE as u64) - offset) as usize;
                let (hashes, _) = bytes[from * 32..to * 32].as_chunks::<32>();
                digests.extend_from_slice(hashes);
            }
            return Ok(Some(RangeChecksums {
                first_offset: first * RANGE_CHUNK_BYTES,
                digests,
            }));
        }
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
                if matches!(binding.provenance, LayoutProvenance::DeferredBody { .. }) {
                    return Err(CatalogError::Incomplete);
                }
                return Ok(None);
            };
            if bytes.len() != ((count as usize - offset).min(DIGESTS_PER_PAGE) * 32) {
                return Err(CatalogError::Corrupt("正文范围摘要页长度不符"));
            }
            require_deferred_page(binding, (offset / DIGESTS_PER_PAGE) as u32, &bytes)?;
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

#[cfg(test)]
mod deferred_tests {
    use super::*;

    #[test]
    fn empty_deferred_body_rejects_any_byte_before_writer_receives_it() {
        let empty = ContentDigest::Sha256(Sha256::digest([]).into());
        let mut body = DeferredUploadDigests::new(&b"x"[..], 0, empty).unwrap();
        assert_eq!(
            body.read(&mut [0]).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        let mut body = DeferredUploadDigests::new(&b""[..], 0, empty).unwrap();
        assert_eq!(body.read(&mut [0]).unwrap(), 0);
        assert!(body.finish().unwrap().hashes().is_empty());
    }

    #[test]
    fn deferred_range_proof_requires_the_exact_whole_stream() {
        let bytes = vec![0x19; (RANGE_CHUNK_BYTES + 512) as usize];
        let whole = ContentDigest::Sha256(Sha256::digest(&bytes).into());
        let mut reader = DeferredUploadDigests::new(&bytes[..], bytes.len() as u64, whole).unwrap();
        std::io::copy(&mut reader, &mut std::io::sink()).unwrap();
        let proof = reader.finish().unwrap();
        assert_eq!(proof.hashes().len(), 2);
        assert_eq!(
            proof.hashes()[0],
            <[u8; 32]>::from(Sha256::digest(&bytes[..RANGE_CHUNK_BYTES as usize]))
        );
        assert_eq!(
            proof.hashes()[1],
            <[u8; 32]>::from(Sha256::digest(&bytes[RANGE_CHUNK_BYTES as usize..]))
        );
        let mut wrong = DeferredUploadDigests::new(
            &bytes[..],
            bytes.len() as u64,
            ContentDigest::Sha256([0; 32]),
        )
        .unwrap();
        std::io::copy(&mut wrong, &mut std::io::sink()).unwrap();
        assert!(wrong.finish().is_err());
        let mut short =
            DeferredUploadDigests::new(&bytes[..512], bytes.len() as u64, whole).unwrap();
        std::io::copy(&mut short, &mut std::io::sink()).unwrap();
        assert!(short.finish().is_err());
    }
}
