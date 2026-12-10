use super::*;

pub(crate) const RANGE_CHUNK_BYTES: u64 = 2 << 20;
const DIGESTS_PER_PAGE: usize = CHUNK_BYTES / 32;
// Keep the atomic metadata publication well below the transaction byte limit.
const MAX_DIGESTS: usize = (1 << 20) / 32;
const RANGE_CHECKSUM_SUBTYPE: u8 = 9;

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
        if size == 0 || size != (self.length - self.offset).min(self.record_bytes) {
            return false;
        }
        self.hash.update(data);
        self.offset += size;
        if self.offset == self.length || self.offset.is_multiple_of(RANGE_CHUNK_BYTES) {
            self.digests
                .push(std::mem::take(&mut self.hash).finalize().into());
        }
        true
    }
}

pub(crate) struct RangeChecksums {
    pub(crate) first_offset: u64,
    pub(crate) digests: Vec<[u8; 32]>,
}

fn range_key(binding: &CopyLayoutBinding, page: u32) -> Result<Vec<u8>> {
    let mut out = namespace_prefix(binding.namespace);
    out.push(RANGE_CHECKSUM_SUBTYPE);
    out.extend_from_slice(&binding.fingerprint()?);
    out.extend_from_slice(&page.to_be_bytes());
    Ok(out)
}

async fn require_current(tr: &Transaction, binding: &CopyLayoutBinding) -> Result<bool> {
    require_namespace(tr, binding.namespace).await?;
    let Some(head) = tr
        .get(&head_key(binding.namespace, binding.file), false)
        .await?
    else {
        return Ok(false);
    };
    let head = decode_head(&head)?;
    Ok(head.version == binding.version
        && head.copy_id == binding.copy
        && head.size == binding.length
        && binding_at(tr, binding.namespace, binding.file, binding.copy)
            .await?
            .as_ref()
            == Some(binding))
}

impl ManagedCatalog {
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
        if !require_current(&tr, binding).await? {
            return Ok(None);
        }
        let mut digests = Vec::with_capacity(end - first);
        for page in first / DIGESTS_PER_PAGE..=(end - 1) / DIGESTS_PER_PAGE {
            let offset = page * DIGESTS_PER_PAGE;
            let Some(bytes) = tr.get(&range_key(binding, page as u32)?, false).await? else {
                return Ok(None);
            };
            if bytes.len() != ((count as usize - offset).min(DIGESTS_PER_PAGE) * 32) {
                return Err(CatalogError::Corrupt("正文范围摘要页长度不符"));
            }
            let from = first.max(offset) - offset;
            let to = end.min(offset + DIGESTS_PER_PAGE) - offset;
            let (hashes, _) = bytes[from * 32..to * 32].as_chunks::<32>();
            digests.extend_from_slice(hashes);
        }
        Ok(Some(RangeChecksums {
            first_offset: first as u64 * RANGE_CHUNK_BYTES,
            digests,
        }))
    }
}
