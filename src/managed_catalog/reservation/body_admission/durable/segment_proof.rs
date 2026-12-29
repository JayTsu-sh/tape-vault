//! Temporary, immutable evidence of bytes consumed by the v3 writer. It
//! grants no permission to execute commands and proves no physical progress.
use super::*;
use crate::error::TapeError;
use crate::tape::commands::BATCH_RECORD_BYTES;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::time::{Duration, Instant};

const SUBTYPE: u8 = 16;
const DOMAIN: &[u8] = b"tape-rs/deferred-segment/1";
const PAGE_BYTES: u64 = 64 << 20;
const RECORD: u64 = BATCH_RECORD_BYTES as u64;
const HEADER: usize = 32 + 1 + 8;

fn prefix(leader: &ActiveFileIntent) -> Vec<u8> {
    record_key_for(leader, SUBTYPE)
}

fn page_key(leader: &ActiveFileIntent, member: usize, offset: u64) -> Vec<u8> {
    let mut key = prefix(leader);
    key.push(member as u8);
    key.extend_from_slice(&offset.to_be_bytes());
    key
}

fn capacity(offset: u64) -> u64 {
    if offset == 0 {
        RANGE_CHUNK_BYTES
    } else {
        PAGE_BYTES - offset % PAGE_BYTES
    }
}

fn invalid() -> CatalogError {
    CatalogError::Corrupt("延迟正文分段证明与原组或原前缀不同")
}

/// Seal only the ordered prefix through this member. A later, separately
/// admitted rolling extension must not invalidate earlier evidence.
fn seal(
    group: &[&BodyAppendAdmission],
    previous: Option<[u8; 32]>,
    key: &[u8],
    payload: &[u8],
) -> [u8; 32] {
    let mut h = Sha256::new().chain_update(DOMAIN).chain_update(key);
    for admission in group {
        let raw = admission.encode();
        h.update((raw.len() as u32).to_be_bytes());
        h.update(raw);
    }
    h.update(previous.unwrap_or_default());
    h.update(payload);
    h.finalize().into()
}

#[derive(Default)]
pub(super) struct Proof {
    pub(super) records: Vec<[u8; 32]>,
    pub(super) seal: Option<[u8; 32]>,
    covered: u64,
}

pub(super) async fn load_at(
    tr: &Transaction,
    group: &[&BodyAppendAdmission],
) -> Result<Vec<Proof>> {
    load_impl_at(tr, group, true).await
}

pub(super) async fn load_seals_at(
    tr: &Transaction,
    group: &[&BodyAppendAdmission],
) -> Result<Vec<Proof>> {
    load_impl_at(tr, group, false).await
}

async fn load_impl_at(
    tr: &Transaction,
    group: &[&BodyAppendAdmission],
    retain_records: bool,
) -> Result<Vec<Proof>> {
    let leader = &group.first().ok_or_else(invalid)?.original;
    let prefix = prefix(leader);
    let mut proofs = group.iter().map(|_| Proof::default()).collect::<Vec<_>>();
    let mut after = None;
    loop {
        let rows = read_page(tr, &prefix, after.as_deref(), 32, false).await?;
        for (key, value) in rows.items {
            let member = usize::from(*key.get(prefix.len()).ok_or_else(invalid)?);
            let proof = proofs.get_mut(member).ok_or_else(invalid)?;
            consume_page(group, member, &key, &value, proof, retain_records)?;
        }
        after = rows.next;
        if after.is_none() {
            return Ok(proofs);
        }
    }
}

fn consume_page(
    group: &[&BodyAppendAdmission],
    member: usize,
    key: &[u8],
    value: &[u8],
    proof: &mut Proof,
    retain_records: bool,
) -> Result<()> {
    let leader = &group.first().ok_or_else(invalid)?.original;
    let offset = proof.covered;
    // Only the final page may be short, even when a client or WRITE
    // failed partway through a page. Never skip a missing page.
    if (offset != RANGE_CHUNK_BYTES && !offset.is_multiple_of(PAGE_BYTES))
        || key != page_key(leader, member, offset)
        || value.len() < HEADER
        || value[32] != 1
    {
        return Err(invalid());
    }
    let len = read_u64(&value[33..HEADER]);
    if len == 0
        || len > capacity(offset)
        || !len.is_multiple_of(RECORD)
        || offset + len > group[member].original.expected_size
        || value.len() != HEADER + (len / RECORD) as usize * 32
    {
        return Err(invalid());
    }
    let next = seal(&group[..=member], proof.seal, key, &value[32..]);
    if next != value[..32] {
        return Err(invalid());
    }
    proof.seal = Some(next);
    proof.covered += len;
    if retain_records {
        proof.records.extend(
            value[HEADER..]
                .chunks_exact(32)
                .map(|h| <[u8; 32]>::try_from(h).unwrap()),
        );
    }
    Ok(())
}

/// The large singleton has an immutable ordered segment chain. Scan in short
/// transactions before the physical barrier and final registration, and
/// recheck the original terminal seal in the final registration transaction.
pub(super) async fn verify_large(
    catalog: &ManagedCatalog,
    member: &BodyAppendAdmission,
    expected: Option<[u8; 32]>,
) -> Result<()> {
    let mut proof = Proof::default();
    let mut after = None;
    let prefix = prefix(&member.original);
    loop {
        let tr = catalog.db.create_trx()?;
        let rows = read_page(&tr, &prefix, after.as_deref(), 32, false).await?;
        for (key, value) in rows.items {
            consume_page(&[member], 0, &key, &value, &mut proof, false)?;
        }
        after = rows.next;
        if after.is_none() {
            break;
        }
    }
    if let Some(expected) = expected {
        if proof.seal != Some(expected) {
            return Err(invalid());
        }
    }
    Ok(())
}

pub(super) async fn require_large_terminal_at(
    tr: &Transaction,
    member: &BodyAppendAdmission,
    expected: Option<[u8; 32]>,
) -> Result<()> {
    let end = (member.original.expected_size - 1) / PAGE_BYTES * PAGE_BYTES;
    let start = end - PAGE_BYTES;
    let key = page_key(&member.original, 0, start);
    let raw = tr.get(&key, false).await?.ok_or_else(invalid)?;
    if raw.len() != HEADER + (PAGE_BYTES / RECORD) as usize * 32
        || raw[32] != 1
        || read_u64(&raw[33..HEADER]) != PAGE_BYTES
        || Some(raw[..32].try_into().unwrap()) != expected
    {
        return Err(invalid());
    }
    if !read_page(tr, &prefix(&member.original), Some(&key), 1, false)
        .await?
        .items
        .is_empty()
    {
        return Err(invalid());
    }
    Ok(())
}

/// A read-only takeover walks one persisted segment page at a time alongside
/// actual tape records. It cannot authorize a WRITE or infer persistence.
pub(super) struct LargeCursor<'a> {
    catalog: &'a ManagedCatalog,
    member: &'a BodyAppendAdmission,
    proof: Proof,
    next: usize,
    ended: bool,
}

impl<'a> LargeCursor<'a> {
    pub(super) fn new(catalog: &'a ManagedCatalog, member: &'a BodyAppendAdmission) -> Self {
        Self {
            catalog,
            member,
            proof: Proof::default(),
            next: 0,
            ended: false,
        }
    }

    pub(super) fn next_record(&mut self) -> Result<Option<[u8; 32]>> {
        if self.ended {
            return Ok(None);
        }
        if self.next == self.proof.records.len() {
            self.proof.records.clear();
            self.next = 0;
            let key = page_key(&self.member.original, 0, self.proof.covered);
            let tr = self.catalog.db.create_trx()?;
            let raw = futures_executor::block_on(tr.get(&key, false))?;
            let Some(raw) = raw else {
                self.ended = true;
                return Ok(None);
            };
            consume_page(&[self.member], 0, &key, &raw, &mut self.proof, true)?;
        }
        let hash = self.proof.records[self.next];
        self.next += 1;
        Ok(Some(hash))
    }
}

/// Local to one member's worker. A lost commit reply is not counted as a
/// confirmed insertion. An identical replay covers bytes without a new write.
#[derive(Default)]
struct PageWrites {
    transactions: usize,
    inserted: usize,
    value_bytes: usize,
    covered: u64,
}

async fn require_page_writer(tr: &Transaction, group: &[&BodyAppendAdmission]) -> Result<()> {
    let member = group.last().ok_or_else(invalid)?;
    let intent = &member.original;
    tr.set_option(foundationdb::options::TransactionOption::Timeout(2000))?;
    let (scan, index) =
        active_volume::observed_at(tr, &intent.library_serial, intent.volume_id).await?;
    if scan.id != intent.volume_scan_id
        || active_volume::recovery_active(tr, intent.volume_id).await?
    {
        return Err(CatalogError::OwnerFenced);
    }
    member.require_current(tr, intent, index).await?;
    if member.paged_visibility {
        let admitted = Box::pin(super::debt::frontier::paged::live_group_at(tr, intent)).await?;
        if admitted.len() < group.len() || !admission_group_matches(&admitted[..group.len()], group)
        {
            return Err(invalid());
        }
        Box::pin(super::debt::frontier::paged::require_reserved_at(
            tr,
            &admitted.iter().collect::<Vec<_>>(),
        ))
        .await?;
        for original in &admitted {
            if member_evidence_exists(tr, &original.original).await?
                || group_manifest_exists(tr, &original.original).await?
            {
                return Err(invalid());
            }
        }
        return Ok(());
    }
    let admitted = deferred_group_rows(tr, intent).await?;
    if admitted.len() < group.len() || !admission_group_matches(&admitted[..group.len()], group) {
        return Err(invalid());
    }
    // Read all original reservations and the absence of durable evidence
    // non-snapshot. Takeover, registration and retirement fence a late commit.
    require_initial_group_at(tr, &admitted.iter().collect::<Vec<_>>()).await?;
    Ok(())
}

async fn stage_range_page(
    catalog: &ManagedCatalog,
    group: &[&BodyAppendAdmission],
    forest: &mut body_layouts::paged_digests::Forest,
    identity: &body_layouts::paged_digests::Identity,
    hashes: &[[u8; 32]],
) -> Result<()> {
    stage_range_page_impl(
        catalog,
        group,
        forest,
        identity,
        hashes,
        #[cfg(test)]
        None,
    )
    .await
}

async fn stage_range_page_impl(
    catalog: &ManagedCatalog,
    group: &[&BodyAppendAdmission],
    forest: &mut body_layouts::paged_digests::Forest,
    identity: &body_layouts::paged_digests::Identity,
    hashes: &[[u8; 32]],
    #[cfg(test)] fault: Option<&RangePageRetryFault>,
) -> Result<()> {
    // The local peaks only advance after the immutable page transaction
    // succeeds. A conflict or lost commit reply retries the same page and
    // verifies existing page/node equality under the original writer fence.
    let previous = &*forest;
    let next = catalog
        .db
        .run(|tr, _| async move {
            tr.set_option(foundationdb::options::TransactionOption::RetryLimit(3))?;
            let result = async {
                require_page_writer(&tr, group).await?;
                let mut tentative = previous.clone();
                tentative.stage(&tr, identity, hashes).await?;
                #[cfg(test)]
                if let Some(fault) = fault {
                    fault
                        .apply(catalog, &tr, group, previous, identity, hashes)
                        .await?;
                }
                Ok(tentative)
            }
            .await;
            // A domain error from immutable node validation may follow staged
            // mutations. Abort the entire transaction rather than committing
            // a partially prepared page through retry_result's inner Err.
            requests::retry_result(result)?
                .map_err(|error| FdbBindingError::CustomError(Box::new(error)))
        })
        .await?;
    *forest = next;
    Ok(())
}

#[cfg(test)]
struct RangePageRetryFault {
    conflict_key: Vec<u8>,
    unknown: bool,
    attempts: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl RangePageRetryFault {
    async fn apply(
        &self,
        catalog: &ManagedCatalog,
        tr: &Transaction,
        group: &[&BodyAppendAdmission],
        previous: &body_layouts::paged_digests::Forest,
        identity: &body_layouts::paged_digests::Identity,
        hashes: &[[u8; 32]],
    ) -> Result<()> {
        if self.attempts.fetch_add(1, Ordering::SeqCst) != 0 {
            return Ok(());
        }
        let other = catalog.db.create_trx()?;
        if self.unknown {
            // Materialize the exact immutable commit in a real isolated FDB
            // transaction, then inject a commit-unknown reply to the retry
            // closure. Its next attempt must adopt the same page only once.
            require_page_writer(&other, group).await?;
            previous.clone().stage(&other, identity, hashes).await?;
            other.commit().await.map_err(foundationdb::FdbError::from)?;
            return Err(CatalogError::Client(foundationdb::FdbError::from_code(
                1021,
            )));
        }
        // Force an actual FDB read conflict after staging the page.
        tr.get(&self.conflict_key, false).await?;
        other.set(&self.conflict_key, b"conflict");
        other.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }
}

#[cfg(test)]
impl ManagedCatalog {
    pub(in crate::managed_catalog) async fn fixture_retry_large_range_page(
        &self,
        admission: &BodyAppendAdmission,
    ) -> Result<()> {
        use body_layouts::paged_digests::{Forest, Identity};
        let identity = Identity::original(&admission.original)?;
        let mut forest = Forest::default();
        let count = admission.original.expected_size.div_ceil(RANGE_CHUNK_BYTES);
        let mut leaves = Vec::new();
        let conflict_key = [
            b"test/large-range-conflict/".as_slice(),
            admission.original.operation_id.as_bytes(),
        ]
        .concat();
        for page in 0..count.div_ceil(1024) {
            let hashes = vec![[page as u8; 32]; (count - page * 1024).min(1024) as usize];
            let expected_leaf: [u8; 32] = Sha256::new()
                .chain_update(b"tape-rs/deferred-range-page/1")
                .chain_update((page as u32).to_be_bytes())
                .chain_update(hashes.as_flattened())
                .finalize()
                .into();
            leaves.push(expected_leaf);
            if page < 2 {
                let fault = RangePageRetryFault {
                    conflict_key: conflict_key.clone(),
                    unknown: page == 1,
                    attempts: std::sync::atomic::AtomicUsize::new(0),
                };
                stage_range_page_impl(
                    self,
                    &[admission],
                    &mut forest,
                    &identity,
                    &hashes,
                    Some(&fault),
                )
                .await?;
                assert_eq!(fault.attempts.load(Ordering::SeqCst), 2);
            } else {
                stage_range_page(self, &[admission], &mut forest, &identity, &hashes).await?;
            }
        }
        assert_eq!(leaves.len(), 33);
        let last = leaves.pop().unwrap();
        while leaves.len() > 1 {
            leaves = leaves
                .chunks_exact(2)
                .map(|pair| {
                    Sha256::new()
                        .chain_update(b"tape-rs/deferred-range-tree/1")
                        .chain_update(pair[0])
                        .chain_update(pair[1])
                        .finalize()
                        .into()
                })
                .collect();
        }
        assert_eq!(forest.finish(&identity)?, vec![leaves[0], last]);
        let tr = self.db.create_trx()?;
        tr.clear(&conflict_key);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }
}

async fn store(
    catalog: &ManagedCatalog,
    group: &[&BodyAppendAdmission],
    previous: Option<[u8; 32]>,
    offset: u64,
    hashes: &[[u8; 32]],
    writes: &mut PageWrites,
) -> Result<[u8; 32]> {
    let member = group.last().ok_or_else(invalid)?;
    let intent = &member.original;
    let len = hashes.len() as u64 * RECORD;
    if !member.is_grouped()
        || len == 0
        || len > capacity(offset)
        || offset
            .checked_add(len)
            .is_none_or(|n| n > intent.expected_size)
        || (offset != RANGE_CHUNK_BYTES && !offset.is_multiple_of(PAGE_BYTES))
        || previous.is_none() != (offset == 0)
    {
        return Err(invalid());
    }
    let key = page_key(&group[0].original, group.len() - 1, offset);
    let mut value = vec![0; 32];
    value.push(1);
    value.extend_from_slice(&len.to_be_bytes());
    value.extend_from_slice(hashes.as_flattened());
    let next = seal(group, previous, &key, &value[32..]);
    value[..32].copy_from_slice(&next);

    let tr = catalog.db.create_trx()?;
    writes.transactions += 1;
    require_page_writer(&tr, group).await?;
    if let Some(previous) = previous {
        let start = match offset {
            RANGE_CHUNK_BYTES => 0,
            PAGE_BYTES => RANGE_CHUNK_BYTES,
            _ => offset - PAGE_BYTES,
        };
        let prior = page_key(&group[0].original, group.len() - 1, start);
        let raw = tr.get(&prior, false).await?.ok_or_else(invalid)?;
        if raw.get(..32) != Some(previous.as_slice())
            || raw.len() != HEADER + ((offset - start) / RECORD) as usize * 32
        {
            return Err(invalid());
        }
    }
    if let Some(existing) = tr.get(&key, false).await? {
        return if existing.as_ref() == value {
            Ok(next)
        } else {
            Err(invalid())
        };
    }
    tr.set(&key, &value);
    tr.commit().await.map_err(foundationdb::FdbError::from)?;
    writes.inserted += 1;
    writes.value_bytes += value.len();
    Ok(next)
}

pub(super) fn clear_at(tr: &Transaction, leader: &ActiveFileIntent) {
    let prefix = prefix(leader);
    tr.clear_range(&prefix, &prefix_end(&prefix));
}

impl BodyAppendAdmission {
    pub(in crate::managed_catalog::reservation) async fn require_no_segments_at(
        &self,
        tr: &Transaction,
    ) -> Result<()> {
        if !read_page(tr, &prefix(&self.original), None, 1, false)
            .await?
            .items
            .is_empty()
        {
            return Err(CatalogError::PoolBusy);
        }
        Ok(())
    }
}

enum PageWork {
    Segment(Vec<[u8; 32]>),
    Range(Vec<[u8; 32]>),
}

struct RecordingReader<'a, R> {
    source: &'a mut DeferredUploadDigests<R>,
    size: u64,
    offset: u64,
    pending: Vec<[u8; 32]>,
    enqueue: &'a mut (dyn FnMut(PageWork) -> std::io::Result<()> + Send),
    failed: &'a AtomicBool,
}

impl<R: Read> RecordingReader<'_, R> {
    fn check_worker(&self) -> std::io::Result<()> {
        if self.failed.load(Ordering::Acquire) {
            return Err(std::io::Error::other("分段证明写入失败"));
        }
        Ok(())
    }

    fn observe_primed(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.check_worker()?;
        if self.offset != 0 || data.is_empty() || data.len() as u64 != self.size.min(RECORD) {
            return Err(std::io::Error::other("延迟正文首记录与原长度不同"));
        }
        self.source.observe(data)?;
        self.record_read(data.len())
    }

    fn record_read(&mut self, n: usize) -> std::io::Result<()> {
        self.offset += n as u64;
        if n != 0 && self.offset.is_multiple_of(RECORD) {
            self.pending.push(self.source.chunk_prefix());
            if self.offset < self.size
                && (self.offset == RANGE_CHUNK_BYTES || self.offset.is_multiple_of(PAGE_BYTES))
            {
                (self.enqueue)(PageWork::Segment(std::mem::take(&mut self.pending)))?;
            }
        }
        if let Some(hashes) = self.source.take_paged_hashes(false) {
            (self.enqueue)(PageWork::Range(hashes))?;
        }
        Ok(())
    }
}

impl<R: Read> Read for RecordingReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.check_worker()?;
        let max = buffer.len().min((RECORD - self.offset % RECORD) as usize);
        let n = self.source.read(&mut buffer[..max])?;
        self.record_read(n)?;
        Ok(n)
    }
}

impl ManagedCatalog {
    /// Queue digests only. The first page never waits for FDB, and there is
    /// at most one in-flight page, one queued and one being filled. Join the
    /// writer before rolling admission, the barrier, or returning any error.
    pub(crate) fn append_group_member<R: Read + Send>(
        &self,
        volume: &mut LtfsVolume<'_>,
        prefix: &[BodyAppendAdmission],
        reader: &mut DeferredUploadDigests<R>,
        metadata: Option<&crate::ltfs::volume::FileMetadata>,
        cap: usize,
    ) -> crate::error::Result<u64> {
        self.append_group_member_with(
            volume,
            prefix,
            reader,
            metadata,
            cap,
            None,
            |volume, path, mut source, _, metadata, size, cap, reservation| {
                volume.append_deferred_managed_file(
                    path,
                    &mut source,
                    metadata,
                    size,
                    cap,
                    reservation,
                )
            },
        )
    }

    pub(crate) fn append_group_member_with<R: Read + Send>(
        &self,
        volume: &mut LtfsVolume<'_>,
        prefix: &[BodyAppendAdmission],
        reader: &mut DeferredUploadDigests<R>,
        metadata: Option<&crate::ltfs::volume::FileMetadata>,
        cap: usize,
        first: Option<crate::scsi::buffer::TransferBuffer>,
        write: impl FnOnce(
            &mut LtfsVolume<'_>,
            &str,
            &mut (dyn Read + Send),
            Option<crate::scsi::buffer::TransferBuffer>,
            Option<&crate::ltfs::volume::FileMetadata>,
            u64,
            usize,
            crate::scsi::reservation::ReservationKey,
        ) -> crate::error::Result<u64>,
    ) -> crate::error::Result<u64> {
        let catalog = |e: CatalogError| TapeError::Catalog(e.to_string());
        let group = prefix.iter().collect::<Vec<_>>();
        validate_ordered_group(&group).map_err(catalog)?;
        let member = group.last().ok_or_else(|| catalog(invalid()))?;
        let intent = &member.original;
        if !member.is_grouped()
            || member.start_block != volume.append_position()
            || !reader.starts_at(intent.expected_size, intent.expected_digest)
        {
            return Err(catalog(invalid()));
        }
        let path = intent.ltfs_path().map_err(catalog)?;
        let failed = AtomicBool::new(false);
        let mut writes = PageWrites::default();
        let mut planned = 0;
        let mut planned_bytes = 0;
        let mut queue_wait = Duration::ZERO;
        let mut join_wait = Duration::ZERO;
        let result = std::thread::scope(|scope| {
            let (pages, incoming) = sync_channel::<PageWork>(1);
            let group = &group;
            let failed = &failed;
            let writes = &mut writes;
            let persist = move || {
                let mut previous = None;
                let large = intent.expected_size > MAX_UPLOAD_DIGEST_BYTES;
                let mut forest = body_layouts::paged_digests::Forest::default();
                let identity =
                    body_layouts::paged_digests::Identity::original(intent).map_err(catalog)?;
                for work in incoming {
                    let result = match work {
                        PageWork::Segment(page) => {
                            let result = futures_executor::block_on(Box::pin(store(
                                self,
                                group,
                                previous,
                                writes.covered,
                                &page,
                                writes,
                            )));
                            if let Ok(next) = result {
                                previous = Some(next);
                                writes.covered += page.len() as u64 * RECORD;
                            }
                            result.map(|_| ())
                        }
                        PageWork::Range(page) => futures_executor::block_on(Box::pin(
                            stage_range_page(self, group, &mut forest, &identity, &page),
                        )),
                    };
                    if let Err(e) = result {
                        failed.store(true, Ordering::Release);
                        return Err(catalog(e));
                    }
                }
                // Incomplete uploads retain the segment prefix; only an exact
                // full set of range pages can be used by the success path.
                let peaks = if large {
                    forest.finish(&identity).ok()
                } else {
                    None
                };
                Ok((previous, peaks))
            };
            // A successful small file needs no worker and no extra transaction.
            let mut start = Some(persist);
            let mut task = None;
            let mut enqueue = |page: PageWork| {
                if let PageWork::Segment(ref hashes) = page {
                    planned += 1;
                    planned_bytes += HEADER + hashes.as_flattened().len();
                }
                if let Some(worker) = start.take() {
                    task = Some(
                        std::thread::Builder::new()
                            .name("ltfsd-segment".into())
                            .spawn_scoped(scope, worker)?,
                    );
                }
                let start = Instant::now();
                let sent = pages.send(page);
                queue_wait += start.elapsed();
                sent.map_err(|_| std::io::Error::other("分段证明线程已停止"))
            };
            let mut source = RecordingReader {
                source: reader,
                size: intent.expected_size,
                offset: 0,
                pending: Vec::new(),
                enqueue: &mut enqueue,
                failed,
            };
            let result = (|| {
                if let Some(primed) = &first {
                    let len = intent.expected_size.min(RECORD) as usize;
                    let data = primed
                        .as_slice()
                        .get(..len)
                        .ok_or_else(|| TapeError::ReadIntegrity("延迟正文首记录缓冲不足"))?;
                    source.observe_primed(data)?;
                }
                write(
                    volume,
                    &path,
                    &mut source,
                    first,
                    metadata,
                    intent.expected_size,
                    cap,
                    member.reservation,
                )
            })()
            .and_then(|size| {
                if size != intent.expected_size || source.offset != intent.expected_size {
                    return Err(TapeError::ReadIntegrity("实际延迟正文长度与原预约不同"));
                }
                Ok(size)
            });
            if result.is_err() {
                volume.retain_deferred_body_attempt(member.reservation);
            }
            if result.is_err() && !source.pending.is_empty() {
                // Preserve the original I/O error if even the final evidence
                // cannot be stored. Its absence never confirms any byte.
                if let Err(error) =
                    (source.enqueue)(PageWork::Segment(std::mem::take(&mut source.pending)))
                {
                    log::warn!("中断上传的分段证明未能排队: {error}");
                }
            }
            let result = result.and_then(|size| {
                if let Some(hashes) = source.source.take_paged_hashes(true) {
                    (source.enqueue)(PageWork::Range(hashes))?;
                }
                Ok(size)
            });
            if result.is_err() {
                volume.retain_deferred_body_attempt(member.reservation);
            }
            drop(source);
            drop(pages);
            if let Some(task) = task {
                let start = Instant::now();
                let saved = task
                    .join()
                    .unwrap_or_else(|_| Err(TapeError::Catalog("分段证明线程异常退出".into())));
                join_wait = start.elapsed();
                if let Err(error) = &saved {
                    volume.retain_deferred_body_attempt(member.reservation);
                    if result.is_err() {
                        log::warn!("中断上传的分段证明未确认: {error}");
                        return result;
                    }
                }
                let (segment, peaks) = saved?;
                reader.segment_seal = segment;
                reader.paged_peaks = peaks;
            }
            result
        });
        if planned != 0 {
            log::info!(
                "分段证明 原组={} 成员={} 覆盖字节={} 计划事务={} 计划页值字节={} 已建事务={} 已确认新增事务={} 已确认新增页值字节={} 入队耗时ns={} 收束耗时ns={}",
                member.batch,
                group.len(),
                writes.covered,
                planned,
                planned_bytes,
                writes.transactions,
                writes.inserted,
                writes.value_bytes,
                queue_wait.as_nanos(),
                join_wait.as_nanos(),
            );
        }
        result
    }
}

#[cfg(test)]
impl BodyAppendAdmission {
    pub(in crate::managed_catalog) fn fixture_segment_key(
        &self,
        member: usize,
        offset: u64,
    ) -> Vec<u8> {
        page_key(&self.original, member, offset)
    }

    pub(in crate::managed_catalog) async fn fixture_replay_segment(
        group: &[Self],
        catalog: &ManagedCatalog,
        hashes: &[[u8; 32]],
    ) -> Result<()> {
        store(
            catalog,
            &group.iter().collect::<Vec<_>>(),
            None,
            0,
            hashes,
            &mut PageWrites::default(),
        )
        .await
        .map(|_| ())
    }
}
