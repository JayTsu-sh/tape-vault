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
}

pub(super) async fn load_at(
    tr: &Transaction,
    group: &[&BodyAppendAdmission],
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
            let offset = proof.records.len() as u64 * RECORD;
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
            let next = seal(&group[..=member], proof.seal, &key, &value[32..]);
            if next != value[..32] {
                return Err(invalid());
            }
            proof.seal = Some(next);
            proof.records.extend(
                value[HEADER..]
                    .chunks_exact(32)
                    .map(|h| <[u8; 32]>::try_from(h).unwrap()),
            );
        }
        after = rows.next;
        if after.is_none() {
            return Ok(proofs);
        }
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
    tr.set_option(foundationdb::options::TransactionOption::Timeout(2000))?;
    let (scan, index) =
        active_volume::observed_at(&tr, &intent.library_serial, intent.volume_id).await?;
    if scan.id != intent.volume_scan_id
        || active_volume::recovery_active(&tr, intent.volume_id).await?
    {
        return Err(CatalogError::OwnerFenced);
    }
    member.require_current(&tr, intent, index).await?;
    let admitted = deferred_group_rows(&tr, intent).await?;
    if admitted.len() < group.len() || !admission_group_matches(&admitted[..group.len()], group) {
        return Err(invalid());
    }
    // Read all original reservations and the absence of durable evidence
    // non-snapshot. Takeover, registration and retirement fence a late commit.
    require_initial_group_at(&tr, &admitted.iter().collect::<Vec<_>>()).await?;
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

struct RecordingReader<'a, R> {
    source: &'a mut DeferredUploadDigests<R>,
    size: u64,
    offset: u64,
    pending: Vec<[u8; 32]>,
    enqueue: &'a mut (dyn FnMut(Vec<[u8; 32]>) -> std::io::Result<()> + Send),
    failed: &'a AtomicBool,
}

impl<R: Read> Read for RecordingReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let stopped = || std::io::Error::other("分段证明写入失败");
        if self.failed.load(Ordering::Acquire) {
            return Err(stopped());
        }
        let max = buffer.len().min((RECORD - self.offset % RECORD) as usize);
        let n = self.source.read(&mut buffer[..max])?;
        self.offset += n as u64;
        if n != 0 && self.offset.is_multiple_of(RECORD) {
            self.pending.push(self.source.chunk_prefix());
            if self.offset < self.size
                && (self.offset == RANGE_CHUNK_BYTES || self.offset.is_multiple_of(PAGE_BYTES))
            {
                (self.enqueue)(std::mem::take(&mut self.pending))?;
            }
        }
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
            |volume, path, mut source, metadata, size, cap, reservation| {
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
        write: impl FnOnce(
            &mut LtfsVolume<'_>,
            &str,
            &mut (dyn Read + Send),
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
            let (pages, incoming) = sync_channel::<Vec<[u8; 32]>>(1);
            let group = &group;
            let failed = &failed;
            let writes = &mut writes;
            let persist = move || {
                let mut previous = None;
                for page in incoming {
                    match futures_executor::block_on(Box::pin(store(
                        self,
                        group,
                        previous,
                        writes.covered,
                        &page,
                        writes,
                    ))) {
                        Ok(next) => previous = Some(next),
                        Err(e) => {
                            failed.store(true, Ordering::Release);
                            return Err(catalog(e));
                        }
                    }
                    writes.covered += page.len() as u64 * RECORD;
                }
                Ok(previous)
            };
            // A successful small file needs no worker and no extra transaction.
            let mut start = Some(persist);
            let mut task = None;
            let mut enqueue = |page: Vec<[u8; 32]>| {
                planned += 1;
                planned_bytes += HEADER + page.as_flattened().len();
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
            let result = write(
                volume,
                &path,
                &mut source,
                metadata,
                intent.expected_size,
                cap,
                member.reservation,
            );
            if result.is_err() {
                volume.retain_deferred_body_attempt(member.reservation);
            }
            if result.is_err() && !source.pending.is_empty() {
                // Preserve the original I/O error if even the final evidence
                // cannot be stored. Its absence never confirms any byte.
                if let Err(error) = (source.enqueue)(std::mem::take(&mut source.pending)) {
                    log::warn!("中断上传的分段证明未能排队: {error}");
                }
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
                reader.segment_seal = saved?;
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
