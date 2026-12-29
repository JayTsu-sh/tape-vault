//! Laboratory-only sequential segments. An open v4 admission blocks all
//! legacy append / cancellation paths. No network endpoint enables v4.
//! Each transition compares the *whole* predecessor and the current fence.
//! A committed claim without proof never authorizes another WRITE.
use super::*;
use crate::error::TapeError;
use std::io::Read;

const MAX_PARTS: u64 = 512;
const VERSION: u8 = 4;
const DOMAIN: &[u8] = b"tape-rs/body-admission/segments/4";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Segment {
    pub(crate) number: u64,
    pub(crate) start: u64,
    pub(crate) length: u64,
    pub(crate) sha256: [u8; 32],
}

impl Segment {
    pub(crate) fn parse(
        range: &str,
        length: u64,
        total: u64,
        number: u64,
        sha256: [u8; 32],
    ) -> Result<Self> {
        let bad = || CatalogError::Invalid("上传区间或长度无效");
        let (span, full) = range
            .strip_prefix("bytes ")
            .and_then(|s| s.split_once('/'))
            .ok_or_else(bad)?;
        let (first, last) = span.split_once('-').ok_or_else(bad)?;
        let decimal = |s: &str| {
            if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
                return Err(bad());
            }
            s.parse::<u64>().map_err(|_| bad())
        };
        let start = decimal(first)?;
        let end = decimal(last)?.checked_add(1).ok_or_else(bad)?;
        if number == 0
            || length == 0
            || decimal(full)? != total
            || end > total
            || end.checked_sub(start) != Some(length)
        {
            return Err(bad());
        }
        Ok(Self {
            number,
            start,
            length,
            sha256,
        })
    }
}

#[derive(Debug, Clone)]
struct Prefix {
    body: BodyAppendAdmission,
    step: u64,
    completed: Vec<[u8; 32]>,
    pending: Option<[u8; 32]>,
}
impl Prefix {
    fn new(body: BodyAppendAdmission, step: u64) -> Result<Self> {
        let total = body.original.expected_size;
        if body.is_deferred()
            || body.grouped
            || step == 0
            || !step.is_multiple_of(RANGE_CHUNK_BYTES)
            || total > MAX_UPLOAD_DIGEST_BYTES
            || total.div_ceil(step) > MAX_PARTS
            || step > 4_u64 << 30
        {
            return Err(CatalogError::Invalid("分段大小、总长或段数超限"));
        }
        Ok(Self {
            body,
            step,
            completed: vec![],
            pending: None,
        })
    }

    fn confirmed(&self) -> u64 {
        (self.completed.len() as u64 * self.step).min(self.body.original.expected_size)
    }
    fn check(&self, part: Segment) -> Result<bool> {
        let i = part
            .number
            .checked_sub(1)
            .ok_or(CatalogError::Invalid("段号从 1 开始"))?;
        let total = self.body.original.expected_size;
        if i.checked_mul(self.step) != Some(part.start)
            || part.start >= total
            || part.length != self.step.min(total - part.start)
        {
            return Err(CatalogError::Invalid("区间与协商段长或段号不匹配"));
        }
        if let Some(saved) = self.completed.get(i as usize) {
            return if *saved == part.sha256 {
                Ok(false)
            } else {
                Err(CatalogError::IdempotencyMismatch)
            };
        }
        if self.pending.is_some() || part.start != self.confirmed() {
            return Err(CatalogError::PoolBusy);
        }
        Ok(true)
    }
    fn encode(&self) -> Vec<u8> {
        let original = self.body.encode();
        let mut out = vec![VERSION];
        out.extend_from_slice(&(original.len() as u32).to_be_bytes());
        out.extend_from_slice(&original);
        out.extend_from_slice(&self.step.to_be_bytes());
        out.push(u8::from(self.pending.is_some()));
        for digest in self.completed.iter().chain(self.pending.iter()) {
            out.extend_from_slice(digest);
        }
        let mut hash = Sha256::new();
        hash.update(DOMAIN);
        hash.update(record_key(&self.body.original));
        hash.update(&out);
        out.extend_from_slice(&hash.finalize());
        out
    }
    fn decode(raw: &[u8], intent: &ActiveFileIntent) -> Result<Self> {
        let bad = || CatalogError::Corrupt("分段预约身份或持久证明无效");
        if raw.len() < 46 || raw[0] != VERSION || raw.len() > 32 * 1024 {
            return Err(bad());
        }
        let stop = 5 + u32::from_be_bytes(raw[1..5].try_into().unwrap()) as usize;
        if stop + 9 + 32 > raw.len() {
            return Err(bad());
        }
        let body = BodyAppendAdmission::decode(
            &raw[5..stop],
            intent.namespace,
            intent.request_epoch,
            intent.operation_id,
        )?;
        if body.original != *intent {
            return Err(bad());
        }
        let mut row = Self::new(body, read_u64(&raw[stop..stop + 8]))?;
        let digests = &raw[stop + 9..raw.len() - 32];
        if !digests.len().is_multiple_of(32)
            || digests.len() as u64 / 32 > intent.expected_size.div_ceil(row.step)
        {
            return Err(bad());
        }
        row.completed = digests
            .chunks_exact(32)
            .map(|d| d.try_into().unwrap())
            .collect();
        if raw[stop + 8] == 1 {
            row.pending = Some(row.completed.pop().ok_or_else(bad)?);
        }
        if row.encode() != raw {
            return Err(bad());
        }
        Ok(row)
    }

    async fn current(&self, tr: &Transaction) -> Result<()> {
        let i = &self.body.original;
        let (_, index) = active_volume::observed_at(tr, &i.library_serial, i.volume_id).await?;
        self.body.require_current(tr, i, index).await?;
        if active_file_attempt_at(tr, &i.request()).await?.as_ref() != Some(i)
            || !claims_match(tr, i).await?
            || active_volume::recovery_active(tr, i.volume_id).await?
            || tr
                .get(&op_key(i.namespace, i.request_epoch, i.operation_id), false)
                .await?
                .is_some()
        {
            return Err(CatalogError::Incomplete);
        }
        Ok(())
    }

    async fn load(c: &ManagedCatalog, i: &ActiveFileIntent) -> Result<Self> {
        let tr = c.db.create_trx()?;
        let raw = tr
            .get(&record_key(i), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let row = Self::decode(&raw, i)?;
        row.current(&tr).await?;
        Ok(row)
    }
    async fn transition(&self, c: &ManagedCatalog, next: &[u8]) -> Result<()> {
        let tr = c.db.create_trx()?;
        let key = record_key(&self.body.original);
        if tr.get(&key, false).await?.as_deref() != Some(self.encode().as_slice()) {
            return Err(CatalogError::PoolBusy);
        }
        self.current(&tr).await?;
        tr.set(&key, next);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }
}

fn tape(error: CatalogError) -> TapeError {
    TapeError::Catalog(error.to_string())
}

#[derive(Default)]
struct Hashes {
    full: Sha256,
    md5: md5::Md5,
    chunk: Sha256,
    offset: u64,
    chunks: Vec<[u8; 32]>,
}
impl Hashes {
    fn update(&mut self, mut bytes: &[u8]) {
        self.full.update(bytes);
        self.md5.update(bytes);
        while !bytes.is_empty() {
            let n = bytes
                .len()
                .min((RANGE_CHUNK_BYTES - self.offset % RANGE_CHUNK_BYTES) as usize);
            self.chunk.update(&bytes[..n]);
            self.offset += n as u64;
            if self.offset.is_multiple_of(RANGE_CHUNK_BYTES) {
                self.chunks
                    .push(std::mem::take(&mut self.chunk).finalize().into());
            }
            bytes = &bytes[n..];
        }
    }
}

struct Input<'a, R> {
    data: R,
    remaining: u64,
    expected: [u8; 32],
    sha: Sha256,
    hashes: &'a mut Hashes,
    eof: bool,
}
impl<R: Read> Read for Input<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.eof || buf.is_empty() {
            return Ok(0);
        }
        let n = self.data.read(buf)?;
        self.remaining = self
            .remaining
            .checked_sub(n as u64)
            .ok_or_else(|| std::io::Error::other("分段正文过长"))?;
        self.sha.update(&buf[..n]);
        self.hashes.update(&buf[..n]);
        if self.remaining == 0 {
            if self.data.read(&mut [0])? != 0
                || <[u8; 32]>::from(self.sha.clone().finalize()) != self.expected
            {
                return Err(std::io::Error::other("分段 EOF 或摘要不符"));
            }
            self.eof = true;
        } else if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "分段正文截断",
            ));
        }
        Ok(n)
    }
}

/// The owned volume cannot escape a failed append, including on cancellation.
pub(crate) struct SegmentedUpload<'a> {
    row: Prefix,
    volume: LtfsVolume<'a>,
    hashes: Hashes,
}

impl<'a> SegmentedUpload<'a> {
    pub(crate) async fn begin(
        c: &ManagedCatalog,
        mut volume: LtfsVolume<'a>,
        route: ActiveLibraryRoute,
        batch: Uuid,
        intent: &ActiveFileIntent,
        step: u64,
    ) -> crate::error::Result<Self> {
        validate_active_file_intent(intent).map_err(tape)?;
        let body = BodyAppendAdmission::new(route, batch, &volume.body_append_start()?, intent)
            .map_err(tape)?;
        let row = Prefix::new(body, step).map_err(tape)?;
        let tr =
            c.db.create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
        if tr
            .get(&record_key(intent), false)
            .await
            .map_err(CatalogError::from)
            .map_err(tape)?
            .is_some()
            || ManagedCatalog::reserve_active_file_at(
                &tr,
                intent,
                control::reclaim::ReclaimProtocolContext::Single,
                Some(&row.body),
                GroupVerification::Unverified,
            )
            .await
            .map_err(tape)?
                != PublishOutcome::Registered
        {
            return Err(tape(CatalogError::PoolBusy));
        }
        tr.set(&record_key(intent), &row.encode());
        tr.commit()
            .await
            .map_err(foundationdb::FdbError::from)
            .map_err(CatalogError::from)
            .map_err(tape)?;
        Ok(Self {
            row,
            volume,
            hashes: Hashes::default(),
        })
    }
    pub(crate) async fn progress(c: &ManagedCatalog, i: &ActiveFileIntent) -> Result<(u64, bool)> {
        let row = Prefix::load(c, i).await?;
        Ok((row.confirmed(), row.pending.is_some()))
    }
    pub(crate) async fn append<R: Read>(
        self,
        c: &ManagedCatalog,
        part: Segment,
        data: R,
    ) -> crate::error::Result<Self> {
        self.append_inner(c, part, data, false).await
    }

    pub(crate) async fn interrupt_after_barrier<R: Read>(
        self,
        c: &ManagedCatalog,
        part: Segment,
        data: R,
    ) -> crate::error::Result<Self> {
        self.append_inner(c, part, data, true).await
    }

    async fn append_inner<R: Read>(
        mut self,
        c: &ManagedCatalog,
        part: Segment,
        data: R,
        interrupt: bool,
    ) -> crate::error::Result<Self> {
        if !self.row.check(part).map_err(tape)? {
            let current = Prefix::load(c, &self.row.body.original)
                .await
                .map_err(tape)?;
            if current.encode() != self.row.encode() {
                return Err(tape(CatalogError::PoolBusy));
            }
            return Ok(self);
        }
        let mut claimed = self.row.clone();
        claimed.pending = Some(part.sha256);
        self.row
            .transition(c, &claimed.encode())
            .await
            .map_err(tape)?;
        let b = &claimed.body;
        let block = u64::from(b.block_size);
        let begin = b.start_block + part.start / block;
        self.volume.require_body_append_end(b.reservation, begin)?;
        let path = b.original.ltfs_path().map_err(tape)?;
        let mut input = Input {
            data,
            remaining: part.length,
            expected: part.sha256,
            sha: Sha256::new(),
            hashes: &mut self.hashes,
            eof: false,
        };
        let count = self
            .volume
            .append_managed_file(&path, &mut input, None, part.length, 8)?;
        if !input.eof || count != part.length {
            return Err(TapeError::ReadIntegrity("分段实际写入长度不符"));
        }
        let end = begin + part.length.div_ceil(block);
        self.volume
            .persist_original_body_append(b.reservation, end)?;
        if interrupt {
            return Err(TapeError::NotReady("模拟屏障后、分段证明登记前中断".into()));
        }
        self.row.completed.push(part.sha256);
        claimed
            .transition(c, &self.row.encode())
            .await
            .map_err(tape)?;
        Ok(self)
    }
}

impl<'a> SegmentedUpload<'a> {
    /// Rebuild all running hashes from the original medium, never from a
    /// client's byte counter. This first slice requires the same writer fence.
    pub(crate) async fn resume(
        c: &ManagedCatalog,
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        intent: &ActiveFileIntent,
    ) -> crate::error::Result<Self> {
        let row = Prefix::load(c, intent).await.map_err(tape)?;
        // A T1 without T2 is recoverable only when *all* expected records
        // are present, with exact EOD, matching hashes and a fresh barrier.
        // A missing/partial segment remains fenced. Never infer nonexecution.
        let mut proven = row.clone();
        if let Some(sha) = proven.pending.take() {
            proven.completed.push(sha);
        }
        let length = proven.confirmed();
        if length == 0 {
            return Err(tape(CatalogError::PoolBusy));
        }
        let b = &row.body;
        let mut volume = LtfsVolume::mount_for_deferred_recovery(device, b.reservation)?;
        let mut hashes = Hashes::default();
        let mut sha = Sha256::new();
        let mut receipts = proven.completed.iter();
        volume.replay_segment_prefix(b.index, b.reservation, b.start_block, length, |bytes| {
            sha.update(bytes);
            hashes.update(bytes);
            if hashes.offset.is_multiple_of(row.step) || hashes.offset == length {
                let digest: [u8; 32] = std::mem::take(&mut sha).finalize().into();
                if receipts.next() != Some(&digest) {
                    return Err(TapeError::ReadIntegrity("续传前缀分段摘要不符"));
                }
            }
            Ok(())
        })?;
        if hashes.offset != length
            || receipts.next().is_some()
            || Prefix::load(c, intent).await.map_err(tape)?.encode() != row.encode()
        {
            return Err(tape(CatalogError::Incomplete));
        }
        volume.restore_segment_layout(
            &intent.ltfs_path().map_err(tape)?,
            b.start_block,
            length,
            hashes.md5.clone(),
            hashes.full.clone(),
        )?;
        if row.pending.is_some() {
            let end = b.start_block + length.div_ceil(u64::from(b.block_size));
            volume.persist_original_body_append(b.reservation, end)?;
            row.transition(c, &proven.encode()).await.map_err(tape)?;
        }
        Ok(Self {
            row: proven,
            volume,
            hashes,
        })
    }

    /// Rejoin the existing whole-body completion protocol. No version is
    /// visible at this point. The caller must still stage, sync and publish.
    pub(crate) async fn finish(
        mut self,
        c: &ManagedCatalog,
    ) -> crate::error::Result<(LtfsVolume<'a>, BodyAppendAdmission, Vec<[u8; 32]>)> {
        let body = &self.row.body;
        let size = body.original.expected_size;
        if self.row.pending.is_some() || self.row.confirmed() != size || self.hashes.offset != size
        {
            return Err(tape(CatalogError::Incomplete));
        }
        let digest: [u8; 32] = self.hashes.full.finalize().into();
        if ContentDigest::Sha256(digest) != body.original.expected_digest {
            return Err(TapeError::ReadIntegrity("续传整文件 SHA-256 不符"));
        }
        if !size.is_multiple_of(RANGE_CHUNK_BYTES) {
            self.hashes.chunks.push(self.hashes.chunk.finalize().into());
        }
        self.volume
            .require_body_append_end(body.reservation, body.end_block)?;
        self.volume.finish_segment_layout(
            &body.original.ltfs_path().map_err(tape)?,
            body.start_block,
            size,
            digest,
            self.hashes.md5.finalize().into(),
        )?;
        self.row.transition(c, &body.encode()).await.map_err(tape)?;
        Ok((self.volume, self.row.body, self.hashes.chunks))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn segment_claim_cannot_skip_or_overwrite_a_proven_range() {
        let (mut intent, route, start) = super::super::tests::original();
        let step = RANGE_CHUNK_BYTES;
        intent.expected_size = 2 * step + 17;
        let admission = BodyAppendAdmission::new(route, Uuid::new_v4(), &start, &intent).unwrap();
        let mut row = Prefix::new(admission, step).unwrap();
        let first = Segment {
            number: 1,
            start: 0,
            length: step,
            sha256: [1; 32],
        };
        let second = Segment {
            number: 2,
            start: step,
            sha256: [2; 32],
            ..first
        };
        assert!(row.check(second).is_err());
        assert!(row.check(first).unwrap());
        row.pending = Some(first.sha256);
        assert!(row.check(first).is_err());
        let mut encoded = row.encode();
        let decoded = Prefix::decode(&encoded, &intent).unwrap();
        assert_eq!(decoded.confirmed(), 0);
        assert!(decoded.check(second).is_err());
        *encoded.last_mut().unwrap() ^= 1;
        assert!(Prefix::decode(&encoded, &intent).is_err());
        row.pending = None;
        row.completed.push(first.sha256);
        assert!(!row.check(first).unwrap());
        assert!(
            row.check(Segment {
                sha256: [7; 32],
                ..first
            })
            .is_err()
        );
        assert!(row.check(second).unwrap());
        assert!(
            row.check(Segment {
                length: step - 1,
                ..second
            })
            .is_err()
        );
        assert!(row.check(Segment { start: 0, ..second }).is_err());
    }

    #[test]
    fn invalid_input_never_supplies_the_last_bytes() {
        for data in [b"ab".as_slice(), b"abcX", b"abd"] {
            let mut hashes = Hashes::default();
            let mut input = Input {
                data,
                remaining: 3,
                expected: Sha256::digest(b"abc").into(),
                sha: Sha256::new(),
                hashes: &mut hashes,
                eof: false,
            };
            let mut output = Vec::new();
            assert!(input.read_to_end(&mut output).is_err());
            assert!(!input.eof && output.len() < 3);
        }
    }

    #[test]
    fn range_requires_one_exact_bounded_interval() {
        for invalid in [
            "bytes 0-4/4",
            "bytes 0-3/*",
            "bytes 3-0/4",
            "bytes 0-1,2-3/4",
            "bytes 0-18446744073709551615/4",
            "bytes +0-3/4",
            "bytes 1-3/4",
            "bytes 0-3/9",
        ] {
            assert!(Segment::parse(invalid, 4, 4, 1, [1; 32]).is_err());
        }
        assert!(Segment::parse("bytes 0-3/4", 4, 4, 0, [1; 32]).is_err());
        let a = Segment::parse(
            "bytes 4294967296-5368709119/10000000000",
            1 << 30,
            10_000_000_000,
            5,
            [1; 32],
        )
        .unwrap();
        assert_eq!(a.start, 4 << 30);
    }
}
