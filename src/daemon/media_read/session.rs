//! One bounded, non-transferable read proof per library execution instance.
//! The client supplies read order; actual extent positioning remains verified.
use super::range::{
    PreparedWholeRead, RangeOutput, RangeRequest, RangeWriter, StreamReadOptions,
    StreamReadRequest, StreamReadTiming,
};
use super::*;
use crate::daemon::executor::{
    DeviceCatalog, ExecRequest, ReadError, operation_guard::Guard, read_queue,
};
use crate::ltfs::mam::{Mam, vcr_is_valid, vcr_matches};
use crate::managed_catalog::{CopyLayoutBinding, RANGE_CHUNK_BYTES, RangeChecksumBuilder};
use crate::tape::commands::{BATCH_RECORD_BYTES, BATCH_RECORDS, VariableBlockReadback};
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{
    AtomicBool,
    Ordering::{Acquire, Relaxed},
};
use std::sync::{Arc, OnceLock, mpsc::Receiver};

mod lease;
pub(super) use lease::ReadLease;
mod follower;
mod whole;

const _: () = assert!(RANGE_CHUNK_BYTES as usize == BATCH_RECORD_BYTES * BATCH_RECORDS);
// Four complete checksum chunks were the first size with a consistent
// batching benefit in the B-library HTTP measurements.
const MIN_FIXED_READ_BYTES: u64 = 8 << 20;
const BODY_PR_WINDOW_BATCHES: usize = 4;
const BODY_PR_WINDOW_TIME: Duration = Duration::from_millis(100);

fn body_pr_window_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("TAPE_RS_WHOLE_READ_PR_WINDOW").as_deref() == Ok("4"))
}

/// Apply the independently bounded read PR window to fixed body READs only.
/// The Guard still checks the live local read/Serving permission twice per CDB.
fn with_body_pr_window<T, F: Fn() -> Result<()>>(
    checked: &Guard<'_, F>,
    bracketed: &Cell<bool>,
    transfer: impl FnOnce(&mut dyn FnMut(&mut [u8]) -> Result<bool>) -> Result<T>,
) -> Result<T> {
    checked.verify_proof()?;
    let mut verified_at = Instant::now();
    let mut batches = 0;
    let drive = TapeDrive::new(checked);
    let result = transfer(&mut |buffer| {
        if batches >= BODY_PR_WINDOW_BATCHES || verified_at.elapsed() >= BODY_PR_WINDOW_TIME {
            checked.verify_proof()?;
            verified_at = Instant::now();
            batches = 0;
        }
        batches += 1;
        bracketed.set(true);
        let result = drive.read_fixed_batch(buffer);
        bracketed.set(false);
        if let Err(error) = &result {
            // A short/unknown response can be classified by TapeDrive after
            // the transport's Guard has returned. Latch it before any mode
            // restores or further commands. Only the existing confirmed ILI
            // return (Ok(false)) permits the established reposition fallback.
            checked.latch_unconfirmed(error);
        }
        result
    })?;
    checked.verify_proof()?;
    Ok(result)
}

struct VcrStart {
    value: Option<bytes::Bytes>,
    retain_previous: bool,
    list: bool,
}

fn start_vcr(
    anchor: Option<&[u8]>,
    omit: bool,
    probe_list: bool,
    mut read_list: impl FnMut() -> Result<Option<bytes::Bytes>>,
    read_direct: impl FnOnce() -> Result<Option<bytes::Bytes>>,
    same_epoch: impl FnOnce() -> bool,
) -> Result<VcrStart> {
    if let Some(anchor) = anchor {
        if omit {
            return Ok(VcrStart {
                value: Some(bytes::Bytes::copy_from_slice(anchor)),
                retain_previous: true,
                list: false,
            });
        }
        let fresh = read_list()?
            .filter(|value| same_epoch() && vcr_is_valid(value) && vcr_matches(anchor, value));
        if fresh.is_some() {
            return Ok(VcrStart {
                value: fresh,
                retain_previous: true,
                list: true,
            });
        }
        return Ok(VcrStart {
            value: read_direct()?,
            retain_previous: false,
            list: false,
        });
    }
    // Probe before the direct query arms the next-write VCR update.
    let listed = if probe_list { read_list()? } else { None };
    let direct = read_direct()?;
    let list = listed
        .as_ref()
        .zip(direct.as_ref())
        .is_some_and(|(list, anchor)| vcr_is_valid(list) && vcr_matches(list, anchor));
    Ok(VcrStart {
        value: direct,
        retain_previous: true,
        list,
    })
}

fn finish_vcr(value: Option<bytes::Bytes>, anchor: &[u8]) -> Result<bytes::Bytes> {
    value
        .filter(|value| vcr_is_valid(value) && vcr_matches(value, anchor))
        .ok_or_else(|| TapeError::Catalog("顺序读期间介质 VCR 改变或不可确认".into()))
}

fn is_fixed_tail(request: RangeRequest, length: u64) -> bool {
    request.end == length
        && request.start.is_multiple_of(RANGE_CHUNK_BYTES)
        && request.end.is_multiple_of(RANGE_CHUNK_BYTES)
        && length.saturating_sub(request.start) >= MIN_FIXED_READ_BYTES
}

pub(crate) struct ReadSession {
    device: String,
    route: ActiveLibraryRoute,
    key: ReservationKey,
    guard: (u64, usize),
    epoch: u64,
    home_handle: Option<Uuid>,
    medium_change: Option<[u8; 32]>,
    last_range: Option<RangeRequest>,
    whole_list_anchor: bool,
    variable_readback: Option<VariableBlockReadback>,
    vcr: Vec<u8>,
    label: LtfsLabel,
    head: ActiveLoadedVolumeHead,
    checkpoint_read_start: Option<u64>,
}

/// Process-local proof. Kept only until this invocation submits UNLOAD.
pub(in crate::daemon) struct ReadHomeProof {
    handle: Uuid,
    epoch: u64,
    medium_change: Option<[u8; 32]>,
}

impl ReadHomeProof {
    pub(in crate::daemon) fn pin<'a>(
        &self,
        device: &'a dyn ScsiTransport,
    ) -> Result<crate::scsi::transport::GuardedLaneScope<'a>> {
        device.pin_guarded_lane(Some(self.handle))
    }

    pub(in crate::daemon) fn verify_dispatch(&self, device: &dyn ScsiTransport) -> Result<()> {
        if device.guarded_handle_id() != Some(self.handle)
            || device.session_epoch() != Some(self.epoch)
            || device.medium_change_token() != self.medium_change
        {
            return Err(TapeError::NotReady(
                "归槽发令前原介质或执行通道已改变".into(),
            ));
        }
        Ok(())
    }
}

impl ReadSession {
    pub(in crate::daemon) fn clear_checkpoint_read_proof(&mut self) {
        self.checkpoint_read_start = None;
    }

    pub(in crate::daemon) fn checkpoint_read_vcr(
        &self,
        device: &dyn ScsiTransport,
        route: ActiveLibraryRoute,
        key: ReservationKey,
        start: u64,
        base: crate::managed_catalog::ActiveIndexIdentity,
        label: &LtfsLabel,
    ) -> Option<&[u8]> {
        (self.checkpoint_read_start == Some(start)
            && self.device == device.identity()
            && self.route == route
            && self.key == key
            && Some(self.guard) == device.execution_guard()
            && Some(self.epoch) == device.session_epoch()
            && self.medium_change == device.medium_change_token()
            && self.head.index == base
            && self.head.volume_id == label.volume_uuid
            && self.label.to_xml().ok()? == label.to_xml().ok()?
            && vcr_is_valid(&self.vcr))
        .then_some(self.vcr.as_slice())
    }

    pub(in crate::daemon) fn retain_append(
        &self,
        writer: &mut crate::ltfs::volume::VolumeSession,
        device: &dyn ScsiTransport,
        start: Option<u64>,
        route: ActiveLibraryRoute,
    ) -> bool {
        self.device == device.identity()
            && self.route == route
            && Some(self.guard) == device.execution_guard()
            && Some(self.epoch) == device.session_epoch()
            && self.label.volume_uuid == self.head.volume_id
            && self.head.index == writer.committed_index_construct().into()
            && writer.after_catalog_read(device, start, self.key, &self.vcr, self.medium_change)
    }

    /// A successful read can witness a read-only return on the same execution.
    /// The caller must bind this exact head again in the FDB unload transaction.
    pub(in crate::daemon) fn home_head(
        &self,
        device: &dyn ScsiTransport,
        route: ActiveLibraryRoute,
        key: ReservationKey,
        volume: Uuid,
        revision: u64,
    ) -> Result<Option<(ActiveLoadedVolumeHead, ReadHomeProof)>> {
        let Some(handle) = self.home_handle else {
            return Ok(None);
        };
        let live = || {
            device.guarded_handle_id() == Some(handle)
                && self.device == device.identity()
                && self.route == route
                && self.key == key
                && Some(self.guard) == device.execution_guard()
                && Some(self.epoch) == device.session_epoch()
                && self.medium_change == device.medium_change_token()
        };
        if self.head.policy_revision != revision
            || self.head.volume_id != volume
            || self.label.volume_uuid != volume
            || self.head.index.volume_uuid != volume
            || !self.head.online
            || self.head.blacklisted
            || !vcr_is_valid(&self.vcr)
            || !live()
        {
            return Ok(None);
        }
        let index = self.head.index;
        let partition = if index.location.partition == self.label.data_partition {
            1
        } else if index.location.partition == self.label.index_partition {
            0
        } else {
            return Ok(None);
        };
        // SG does not expose a global medium-change token. VCR alone must
        // never identify a cartridge. Require its live VCI to match the
        // volume and committed index of the already verified read.
        let vci = Mam::with_partition(device, partition).read_vci_deferred()?;
        if !live() {
            return Err(TapeError::NotReady("归槽前读会话已改变".into()));
        }
        let Some(vci) = vci else {
            return Ok(None);
        };
        if vci.volume_uuid != volume {
            return Err(TapeError::NotReady("归槽前卷身份或读会话已改变".into()));
        }
        if vci.generation != index.generation
            || vci.block != index.location.start_block
            || !vcr_is_valid(&vci.vcr)
            || !vcr_matches(&vci.vcr, &self.vcr)
        {
            return Ok(None);
        }
        let current = Mam::with_partition(device, 0).read_vcr_deferred()?;
        if !live() {
            return Err(TapeError::NotReady("归槽前读会话已改变".into()));
        }
        let Some(current) = current else {
            return Ok(None);
        };
        if !vcr_is_valid(&current) || !vcr_matches(&current, &self.vcr) {
            return Err(TapeError::NotReady(
                "归槽前介质变更记录或读会话已改变".into(),
            ));
        }
        Ok(Some((
            self.head,
            ReadHomeProof {
                handle,
                epoch: self.epoch,
                medium_change: self.medium_change,
            },
        )))
    }

    /// Use a complete read's label only within the original drive execution.
    /// The writer must still recover the physical index and EOD independently.
    pub(crate) fn label_for_append(
        &self,
        device: &dyn ScsiTransport,
        route: ActiveLibraryRoute,
        key: ReservationKey,
        head: ActiveLoadedVolumeHead,
    ) -> Result<Option<&LtfsLabel>> {
        if self.device != device.identity()
            || self.route != route
            || self.key != key
            || Some(self.guard) != device.execution_guard()
            || Some(self.epoch) != device.session_epoch()
            || self.head != head
            || self.label.volume_uuid != head.volume_id
        {
            return Ok(None);
        }
        TapeDrive::new(device).test_unit_ready_once()?;
        Ok(
            (Some(self.epoch) == device.session_epoch() && self.append_medium_matches(device)?)
                .then_some(&self.label),
        )
    }

    pub(crate) fn append_medium_matches(&self, device: &dyn ScsiTransport) -> Result<bool> {
        let epoch = device.session_epoch();
        let vcr = Mam::with_partition(device, 0).read_vcr_from_attribute_list()?;
        Ok(epoch == device.session_epoch()
            && self.medium_change == device.medium_change_token()
            && vcr
                .as_ref()
                .is_some_and(|vcr| vcr_is_valid(vcr) && vcr_matches(&self.vcr, vcr)))
    }
}

/// Only the original guarded recall may also supply a qualification label.
/// A fresh DP checkpoint receipt is consumed exclusively by a loaded GET.
pub(crate) enum MountedReadLabel {
    Recalled(RecallReadLabel),
    Checkpoint {
        proof: Box<crate::ltfs::volume::CheckpointReadLabel>,
        mount: Option<crate::managed_catalog::RecallMount>,
        owner: DriveReadOwner,
        writer: u64,
        route: ActiveLibraryRoute,
    },
}

pub(crate) struct RecallReadLabel {
    label: LtfsLabel,
    device: String,
    epoch: u64,
    guard: (u64, usize),
    guarded_handle: Option<uuid::Uuid>,
}

impl MountedReadLabel {
    pub(crate) fn witnessed(label: LtfsLabel, device: &dyn ScsiTransport) -> Option<Self> {
        Some(Self::Recalled(RecallReadLabel {
            label,
            device: device.identity().into(),
            epoch: device.session_epoch()?,
            guard: device.execution_guard()?,
            guarded_handle: device.guarded_handle_id(),
        }))
    }

    pub(crate) fn witnessed_label(
        &self,
        device: &dyn ScsiTransport,
        volume: Uuid,
    ) -> Option<&LtfsLabel> {
        let Self::Recalled(recalled) = self else {
            return None;
        };
        (recalled.guarded_handle.is_some()
            && recalled.guarded_handle == device.guarded_handle_id()
            && recalled.matches(device, volume))
        .then_some(&recalled.label)
    }
}

impl RecallReadLabel {
    fn matches(&self, device: &dyn ScsiTransport, volume: Uuid) -> bool {
        self.label.volume_uuid == volume
            && self.device == device.identity()
            && Some(self.epoch) == device.session_epoch()
            && Some(self.guard) == device.execution_guard()
    }
}

pub(crate) struct FollowingRead<'a> {
    pub(crate) requests: &'a mut VecDeque<ExecRequest>,
    pub(crate) command_started: &'a Cell<bool>,
    pub(crate) arrivals: &'a Receiver<ExecRequest>,
    pub(crate) deferred: &'a mut Option<ExecRequest>,
    pub(crate) overflow: &'a mut VecDeque<ExecRequest>,
    pub(in crate::daemon) head: Option<(&'a DeviceCatalog, read_queue::Demand<'a>)>,
    pub(crate) outcomes:
        &'a mut [Option<std::result::Result<FollowerDelivery, ReadError>>; MAX_FOLLOWING_READS],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FollowerDelivery {
    Complete,
    ReceiverClosed,
    PrefixInterrupted,
}

fn sample_following_request<'a>(
    requests: &'a mut VecDeque<ExecRequest>,
    late_arrivals: Option<&Receiver<ExecRequest>>,
) -> Option<&'a ExecRequest> {
    if requests.is_empty()
        && let Some(request) = late_arrivals.and_then(|queue| queue.try_recv().ok())
    {
        requests.push_back(request);
    }
    requests.front()
}

#[cfg(test)]
#[test]
fn late_read_sampling_never_skips_the_first_queued_request() {
    let (send, arrivals) = std::sync::mpsc::channel();
    let mut requests = VecDeque::new();
    assert!(sample_following_request(&mut requests, Some(&arrivals)).is_none());

    send.send(ExecRequest::Shutdown { done: None }).unwrap();
    let (done, _) = std::sync::mpsc::channel();
    send.send(ExecRequest::Shutdown { done: Some(done) })
        .unwrap();

    // If the worker already deferred a command, this look-ahead is disabled.
    assert!(sample_following_request(&mut requests, None).is_none());
    assert!(matches!(
        sample_following_request(&mut requests, Some(&arrivals)),
        Some(ExecRequest::Shutdown { done: None })
    ));
    assert!(matches!(
        sample_following_request(&mut requests, Some(&arrivals)),
        Some(ExecRequest::Shutdown { done: None })
    ));
    assert!(matches!(
        arrivals.try_recv().unwrap(),
        ExecRequest::Shutdown { done: Some(_) }
    ));
}

enum SessionBody {
    File(File),
    Streamed,
}

impl ActiveMediaReader<'_> {
    async fn verify_closing_loaded_whole_read(
        &self,
        owner: &DriveReadOwner,
        path: &[u8],
        expected_object: (Uuid, u64),
        source: &ActiveReadSource,
        head: ActiveLoadedVolumeHead,
    ) -> Result<()> {
        if owner.claim.reservation() != self.key {
            return Err(TapeError::NotReady("驱动器读取不属于本轮执行许可".into()));
        }
        let (current, current_head) = self
            .catalog
            .closing_loaded_read_snapshot(
                self.serial,
                path,
                &source.placement().barcode,
                self.route,
                owner,
            )
            .await
            .map_err(|error| TapeError::Catalog(error.to_string()))?;
        self.check_device_owner()?;
        if let Some(metadata) = current.as_ref().map(ActiveReadSource::metadata)
            && (metadata.id, metadata.head.version) != expected_object
        {
            return Err(TapeError::ReadIntegrity("读带期间对象版本已变化"));
        }
        if current.as_ref() != Some(source) || current_head != Some(head) {
            return Err(TapeError::Catalog("顺序读期间原文件或卷头改变".into()));
        }
        log::debug!("整对象同版本目录核验通过 file={}", expected_object.0);
        Ok(())
    }

    pub(super) fn start_loaded_read_lease(
        &self,
        owner: &DriveReadOwner,
        binding: &CopyLayoutBinding,
        output: Option<&RangeOutput>,
    ) -> Result<ReadLease> {
        let catalog = self.catalog.clone();
        let serial = self.serial.to_owned();
        let route = self.route;
        let owner = owner.clone();
        let binding = binding.clone();
        let cancel_stream = output.map(RangeOutput::cancellation);
        ReadLease::start(
            move || {
                futures_executor::block_on(
                    catalog.require_current_read_copy(&serial, route, &owner, &binding),
                )
                .map_err(|error| TapeError::Catalog(error.to_string()))
            },
            move || {
                if let Some(cancel) = cancel_stream {
                    cancel.send_replace(true);
                }
            },
        )
    }

    /// Reuse the label while the device and the FDB volume head stay unchanged.
    pub(crate) async fn read_loaded_with_session(
        &self,
        owner: &DriveReadOwner,
        path: &[u8],
        pool: Uuid,
        spool_dir: &Path,
        session: (&mut Option<ReadSession>, Option<MountedReadLabel>),
        object: Option<(Uuid, u64)>,
    ) -> Result<Option<File>> {
        let target = ReadTarget::LoadedDrive(path, owner, object);
        match self
            .read_session(target, pool, spool_dir, session, None, None, None)
            .await?
        {
            Some(SessionBody::File(file)) => Ok(Some(file)),
            None => self
                .read_loaded_drive(owner, path, pool, spool_dir, object)
                .await
                .map(|read| read.map(|value| value.file)),
            _ => unreachable!("whole read returned a range"),
        }
    }

    pub(crate) async fn stream_loaded_with_session(
        &self,
        target: &crate::daemon::executor::LoadedRead,
        owner: &DriveReadOwner,
        spool_dir: &Path,
        session: (&mut Option<ReadSession>, Option<MountedReadLabel>),
        stream: (StreamReadRequest, &RangeOutput),
        prepared: Option<PreparedWholeRead>,
        following: Option<FollowingRead<'_>>,
    ) -> Result<bool> {
        use crate::daemon::executor::LoadedRead;
        let (target, pool) = match target {
            LoadedRead::File { path, pool, object } => (
                ReadTarget::LoadedDrive(path.as_bytes(), owner, *object),
                *pool,
            ),
            LoadedRead::Replica(selection) => {
                (ReadTarget::Replica(selection, Some(owner)), selection.pool)
            }
        };
        match self
            .read_session(
                target,
                pool,
                spool_dir,
                session,
                Some(stream),
                prepared,
                following,
            )
            .await?
        {
            Some(SessionBody::Streamed) => Ok(true),
            None => Ok(false),
            _ => unreachable!("stream read returned a file"),
        }
    }

    async fn read_session(
        &self,
        target: ReadTarget<'_>,
        pool: Uuid,
        spool_dir: &Path,
        (saved, mounted_label): (&mut Option<ReadSession>, Option<MountedReadLabel>),
        stream: Option<(StreamReadRequest, &RangeOutput)>,
        prepared: Option<PreparedWholeRead>,
        mut following: Option<FollowingRead<'_>>,
    ) -> Result<Option<SessionBody>> {
        if let Some((_, output)) = stream {
            output.check_live()?;
        }
        let Some(source) = target.resolve(self).await? else {
            return Ok(None);
        };
        require_pool(Some(pool), source.placement().pool_id)?;
        let authority = target.authority(source.copy().volume_id);
        let fence = authority.catalog_fence(self);
        let binding = source.layout_binding();
        let mut whole_digest = None;
        let mut empty = false;
        let window_allowed = matches!(
            stream,
            Some((
                StreamReadRequest::Whole { .. } | StreamReadRequest::S3Range { .. },
                _
            ))
        );
        let range = match stream {
            Some((StreamReadRequest::Range(request), output)) => Some((request, output)),
            Some((StreamReadRequest::S3Range { start, end }, output)) => {
                if matches!(target, ReadTarget::LoadedDrive(_, _, None)) {
                    return Err(TapeError::ReadIntegrity("S3 范围读取缺少已准入的对象版本"));
                }
                let metadata = source.metadata();
                Some((
                    RangeRequest {
                        file: metadata.id,
                        version: metadata.head.version,
                        start,
                        end,
                    },
                    output,
                ))
            }
            Some((StreamReadRequest::Whole { object, length }, output)) => {
                let metadata = source.metadata();
                if object.is_some_and(|id| id != (metadata.id, metadata.head.version))
                    || length != source.copy().size
                {
                    return Err(TapeError::NotReady(
                        "整对象读取期间对象版本或长度改变".into(),
                    ));
                }
                let ContentDigest::Sha256(digest) = source.copy().content_digest else {
                    return Ok(None);
                };
                whole_digest = Some(digest);
                empty = length == 0;
                Some((
                    RangeRequest {
                        file: metadata.id,
                        version: metadata.head.version,
                        start: 0,
                        end: length,
                    },
                    output,
                ))
            }
            None => None,
        };
        let mut prepared_buffers = None;
        let expected = if let Some((request, _)) = range.filter(|_| !empty) {
            let metadata = source.metadata();
            if metadata.id != request.file || metadata.head.version != request.version {
                return Err(TapeError::ReadIntegrity("范围读取期间对象版本改变"));
            }
            let Some(binding) = binding else {
                return Ok(None);
            };
            if whole_digest.is_some()
                && let Some((checksums, buffers)) =
                    prepared.and_then(|value| value.matching(binding))
            {
                prepared_buffers = Some(buffers);
                Some(checksums)
            } else {
                let Some(checksums) = self
                    .catalog
                    .read_range_checksums(binding, request.start, request.end)
                    .await
                    .map_err(|e| TapeError::Catalog(e.to_string()))?
                else {
                    return Ok(None);
                };
                Some(checksums)
            }
        } else {
            None
        };
        let previous = saved.take();
        if source.layout_binding().is_none()
            || source.needs_marker_upgrade()
            || source.copy().media.is_some()
            || !matches!(source.copy().content_digest, ContentDigest::Sha256(_))
            || self.device.session_epoch().is_none()
        {
            drop(previous);

            return Ok(None);
        }
        // Admission precedes label/body reads and no bytes escape this
        // anonymous file before the final data, catalog and device checks.
        let file = if range.is_none() {
            Some(retry_after_space_reclaim(
                || download_file(spool_dir, source.copy().size, self.storage),
                || reclaim_cache_space(spool_dir, self.storage),
            )?)
        } else {
            None
        };
        let head = self
            .catalog
            .active_loaded_volume_head_with_fence(
                self.serial,
                &source.placement().barcode,
                self.route,
                fence,
            )
            .await
            .map_err(|e| TapeError::Catalog(e.to_string()))?
            .ok_or_else(|| TapeError::Catalog("顺序读卷缺少当前归属".into()))?;
        if head.volume_id != source.source.volume_uuid
            || head.pool_id != source.placement().pool_id
            || head.index.generation < source.source.generation
            || (head.index.generation == source.source.generation && head.index != source.source)
        {
            return Err(TapeError::Catalog("顺序读来源与当前卷头不一致".into()));
        }
        if !head.online || head.blacklisted {
            return Err(TapeError::MediaUnavailable {
                barcode: source.placement().barcode.clone(),
            });
        }
        let epoch = self.device.session_epoch();
        let medium_change = self.device.medium_change_token();
        let guard = self
            .device
            .execution_guard()
            .ok_or_else(|| TapeError::NotReady("顺序读缺少原执行守卫".into()))?;
        // Do not consume a reset UA and then accept an old proof.
        let previous = previous.filter(|s| {
            s.device == self.device.identity()
                && s.route == self.route
                && s.key == self.key
                && s.guard == guard
                && Some(s.epoch) == epoch
                && (range.is_none() || s.medium_change == medium_change)
                && s.head == head
        });
        if let Some((_, output)) = range {
            output.check_live()?;
        }
        if previous.is_some() {
            self.device
                .execute_no_data(&crate::scsi::cdb::test_unit_ready(), 10_000)?;
        }
        self.check_device_owner()?;
        let previous = previous.filter(|_| self.device.session_epoch() == epoch);
        // The direct query arms IBM's VCR update on the next write.
        // A successful, list-verified whole GET can also anchor the next
        // whole GET on the same verified device execution and volume head.
        let range_continuation = previous.as_ref().is_some_and(|session| {
            range.is_some_and(|(next, _)| {
                session.last_range.is_some_and(|last| next.continues(last))
            })
        });
        let whole_continuation = whole_digest.is_some()
            && !empty
            && previous
                .as_ref()
                .is_some_and(|session| session.whole_list_anchor);
        let continuation = previous
            .as_ref()
            .filter(|_| range_continuation || whole_continuation);
        let mam = Mam::with_partition(self.device, 0);
        let reusing_anchor = continuation.is_some();
        // The cross-object path must perform fresh VCR list checks.
        let omit_vcr = range_continuation && medium_change.is_some();
        let fixed_tail = matches!(stream, Some((StreamReadRequest::S3Range { .. }, _)))
            && matches!(target, ReadTarget::LoadedDrive(_, _, Some(_)))
            && source.copy().media.is_none()
            && !matches!(
                source.copy().origin,
                crate::managed_catalog::CopyOrigin::DeferredBody { .. }
            )
            && range.is_some_and(|(request, _)| is_fixed_tail(request, source.copy().size));
        let probe_list = fixed_tail
            || (medium_change.is_none()
                && range.is_some_and(|(request, _)| request.end.is_multiple_of(RANGE_CHUNK_BYTES)));
        let VcrStart {
            value: vcr,
            retain_previous,
            list: list_vcr,
        } = start_vcr(
            continuation.map(|session| session.vcr.as_slice()),
            omit_vcr,
            probe_list,
            || mam.read_vcr_from_attribute_list(),
            || mam.read_vcr(),
            || self.device.session_epoch() == epoch,
        )?;
        let previous = previous.filter(|_| retain_previous);
        self.check_readable_for(authority).await?;
        let Some(vcr) = vcr.filter(|v| vcr_is_valid(v)) else {
            drop(previous);
            drop(file);

            return Ok(None);
        };
        let reusable =
            previous.filter(|s| self.device.session_epoch() == epoch && vcr_matches(&s.vcr, &vcr));
        if reusing_anchor && (omit_vcr || list_vcr) && reusable.is_none() {
            return Err(TapeError::NotReady("顺序续读准备期间设备代次改变".into()));
        }
        let same_session_medium = reusable
            .as_ref()
            .is_none_or(|session| session.medium_change == medium_change);
        let reservation = crate::scsi::reservation::ReadHolderCheck::default();
        let mut checkpoint_lane = None;
        let mut session = match reusable {
            Some(session) => session,
            None => {
                if let Some((_, output)) = range {
                    output.check_live()?;
                }
                let mut home_handle = self.device.guarded_handle_id();
                let mut label = match mounted_label {
                    Some(MountedReadLabel::Checkpoint { proof, .. }) => {
                        match proof.into_read(self.device, self.key, head, &vcr) {
                            Some((label, lane)) => {
                                checkpoint_lane = Some(lane);
                                label
                            }
                            None => read_label_only(self.device)?,
                        }
                    }
                    Some(MountedReadLabel::Recalled(recalled))
                        if recalled.matches(self.device, head.volume_id) =>
                    {
                        // A recalled label must come from this very handle.
                        home_handle = home_handle.filter(|id| Some(*id) == recalled.guarded_handle);
                        recalled.label
                    }
                    _ => read_label_only(self.device)?,
                };
                if let Some(lane) = &checkpoint_lane {
                    // Use the body's PR check at this existing ownership boundary.
                    // A confirmed FULL STATUS rejection advances the SG epoch.
                    // KEYS + RESERVATION must succeed before a fresh label read.
                    self.check_read_catalog_for(authority).await?;
                    reservation.verify(self.device, self.key, || self.check_device_permission())?;
                    if reservation.uses_legacy() {
                        checkpoint_lane = None;
                        label = read_label_only(self.device)?;
                    } else {
                        lane.require_current(self.device)?;
                    }
                }
                if label.volume_uuid != head.volume_id {
                    return Err(TapeError::Catalog("顺序读介质卷 UUID 不符".into()));
                }
                if checkpoint_lane.is_none() {
                    self.check_readable_for(authority).await?;
                }
                ReadSession {
                    device: self.device.identity().into(),
                    route: self.route,
                    key: self.key,
                    guard,
                    epoch: 0,
                    home_handle,
                    medium_change,
                    last_range: None,
                    whole_list_anchor: false,
                    variable_readback: None,
                    vcr: vcr.to_vec(),
                    label,
                    head,
                    checkpoint_read_start: None,
                }
            }
        };
        let mut variable_readback = session.variable_readback.take().filter(|_| {
            whole_digest.is_some() && list_vcr && same_session_medium && session.whole_list_anchor
        });
        let plan = self
            .prepare_catalog_body_plan(authority, &source, &session.label, spool_dir, || {
                reclaim_cache_space(spool_dir, self.storage)
            })
            .await?;
        let tracked =
            crate::daemon::executor::monitor::Tracked::new(self.device, "sequential_read");
        let body_reader = ActiveMediaReader {
            reclaim: None,
            catalog: self.catalog,
            device: &tracked,
            serial: self.serial,
            route: self.route,
            key: self.key,
            permission: self.permission,
            storage: self.storage,
        };
        let measure =
            (range.is_none() || whole_digest.is_some()) && plan.length() >= MIN_FIXED_READ_BYTES;
        let pr_time = Cell::new(Duration::ZERO);
        let (ReadAuthority::LoadedDrive(owner), Some(binding)) = (authority, binding) else {
            return Err(TapeError::NotReady("顺序读缺少原副本和驱动器执行权".into()));
        };
        if let Some((_, output)) = range {
            output.check_live()?;
        }
        let started = Instant::now();
        let lease =
            self.start_loaded_read_lease(owner, binding, range.map(|(_, output)| output))?;
        let admission_time = started.elapsed();
        let reject_error = || {
            if let Some(error) = tracked.error() {
                Err(TapeError::NotReady(format!(
                    "顺序读遇到介质或设备异常，须重新核验: {}",
                    error.message
                )))
            } else {
                Ok(())
            }
        };
        let check_local = || {
            lease.check()?;
            body_reader.check_device_permission()
        };
        let bracketed_read = Cell::new(false);
        let follower_command_started = following
            .as_ref()
            .map(|following| following.command_started);
        let follower_fault = follower::SharedFault::default();
        let verify_command = |check_local: &dyn Fn() -> Result<()>, bracketed: bool| {
            let check_current = || {
                follower_fault.check()?;
                check_local()
            };
            reject_error()?;
            check_current()?;
            let round = body_reader.key.round();
            let path_deadline = self
                .permission
                .deadline(round, Phase::Serving)
                .or_else(|| self.permission.deadline(round, Phase::Execution))
                .ok_or_else(|| TapeError::OwnershipLost {
                    device: body_reader.device.identity().into(),
                    detail: "读取设备的执行许可已失效".into(),
                })?;
            let path_rechecked = self.device.wait_for_device_path(path_deadline)?;
            if path_rechecked {
                check_current()?;
            }
            if path_rechecked || !bracketed {
                let start = measure.then(Instant::now);
                reservation.verify(body_reader.device, body_reader.key, &check_current)?;
                check_current()?;
                if let Some(start) = start {
                    pr_time.set(pr_time.get() + start.elapsed());
                }
            }
            reject_error()
        };
        let authorize = || verify_command(&check_local, bracketed_read.get());
        // Revalidate after the command's own PR check. Once the read starts
        // moving tape or switching modes, the bracketed guard rejects any
        // subsequent UA instead of retrying under a stale label.
        let preparing = Cell::new(true);
        let preflight = |cdb: &[u8]| {
            if preparing.get()
                && let Some(lane) = &checkpoint_lane
            {
                lane.require_current(self.device)?;
                if crate::scsi::transport::changes_session(cdb)
                    || cdb.first() == Some(&crate::scsi::cdb::opcode::READ_6)
                {
                    preparing.set(false);
                }
            }
            Ok(())
        };
        let checked = if checkpoint_lane.is_some() {
            Guard::new_bracketed_read(&tracked, authorize).with_preflight(&preflight)
        } else {
            Guard::new(&tracked, authorize)
        };
        let mut queued_plans = if let Some(following) = following.as_mut()
            && let Some((control, head)) = following.head
            && let ReadAuthority::LoadedDrive(owner) = authority
        {
            let queued_plans = read_queue::collect(
                control,
                head,
                owner,
                following.arrivals,
                following.requests,
                following.overflow,
                following.deferred,
            )
            .await;
            let output_live = range.map_or(Ok(()), |(_, output)| output.check_live());
            // A revoked lease can itself cancel the output. Preserve the
            // ownership failure instead of treating it as a client disconnect.
            check_local()?;
            output_live?;
            queued_plans
        } else {
            Vec::new()
        };
        if range.is_some()
            && medium_change.is_some()
            && self.device.medium_change_token() != medium_change
        {
            return Err(TapeError::NotReady(
                "顺序读开始前共享介质变化证明失效".into(),
            ));
        }
        let mut collector = None;
        let mut successors = Vec::new();
        let mut published_prefix_aborted = false;
        let mut corrupt_follower = false;
        let (following_requests, mut following_outcomes) = match following {
            Some(following) => (
                Some((
                    following.requests,
                    (following.deferred.is_none() && following.overflow.is_empty())
                        .then_some(following.arrivals),
                )),
                Some(following.outcomes),
            ),
            None => (None, None),
        };
        let (body, mut last_frame) = match (range, expected, file) {
            (Some((_, output)), None, None) if empty => {
                output.check_live()?;
                if plan.length() != 0 || whole_digest != Some(Sha256::digest([]).into()) {
                    return Err(self
                        .reject_read_integrity(authority, &source, "空对象正文摘要不符")
                        .await);
                }
                (SessionBody::Streamed, Some(bytes::Bytes::new()))
            }
            (Some((request, output)), Some(checksums), None) => {
                output.check_live()?;
                let mut extents = plan.extents();
                let Some(extent) = extents.next().transpose()? else {
                    return Ok(None);
                };
                let record_size = u64::from(plan.block_size());
                if extent.byte_offset != 0
                    || extent.byte_count != plan.length()
                    || extents.next().is_some()
                    || !RANGE_CHUNK_BYTES.is_multiple_of(record_size)
                {
                    return Ok(None);
                }
                let start = checksums.first_offset;
                let end = (request.end.div_ceil(RANGE_CHUNK_BYTES) * RANGE_CHUNK_BYTES)
                    .min(plan.length());
                let block = extent
                    .start_block
                    .checked_add(start / record_size)
                    .ok_or_else(|| TapeError::Catalog("范围起始记录溢出".into()))?;
                let partition = crate::ltfs::volume::partition_char_to_num(
                    extent.partition,
                    [session.label.index_partition, session.label.data_partition],
                )?;
                if list_vcr
                    && matches!(target, ReadTarget::LoadedDrive(_, _, Some(_)))
                    && end == plan.length()
                    && ((whole_digest.is_some() && start == 0 && end == follower::LENGTH)
                        || (fixed_tail && start == request.start))
                    && record_size == BATCH_RECORD_BYTES as u64
                    && extent.partition == session.label.data_partition
                    && let Some(next) = block
                        .checked_add((end - start) / record_size)
                        .filter(|&next| next <= u64::from(u32::MAX))
                    && let Some((requests, late_arrivals)) = following_requests
                {
                    // A head admitted without an existing prefix can still sample
                    // one late arrival. Never wait for arrivals or pass a boundary.
                    let _ = sample_following_request(requests, late_arrivals);
                    let head_batch =
                        super::range::buffer_bytes(whole_digest.is_some(), end - start);
                    let limit = if head_batch <= RANGE_CHUNK_BYTES as usize {
                        MAX_FOLLOWING_READS
                    } else {
                        1
                    };
                    let deadline = tokio::time::Instant::now() + Duration::from_millis(50);
                    let mut next = next;
                    for request in requests.iter().take(limit) {
                        let Ok(Some(successor)) = tokio::time::timeout_at(
                            deadline,
                            follower::Follower::prepare(
                                self,
                                request,
                                owner,
                                &session,
                                next,
                                &mut queued_plans,
                            ),
                        )
                        .await
                        else {
                            break;
                        };
                        next = successor.end;
                        successors.push(successor);
                    }
                }
                let drive = TapeDrive::new(&checked);
                let stream_body_started = Instant::now();
                let used_prefetch = prepared_buffers.is_some();
                let mut head_timing = None;
                let timing = measure.then(|| Arc::new(StreamReadTiming::default()));
                let head_verified = AtomicBool::new(false);
                let overlap_prefix = whole_digest.is_some()
                    && successors.len() == MAX_FOLLOWING_READS
                    && !matches!(
                        source.copy().origin,
                        crate::managed_catalog::CopyOrigin::DeferredBody { .. }
                    );
                let mut options = StreamReadOptions::new(
                    whole_digest.map(|_| end - start),
                    prepared_buffers,
                    timing.as_ref(),
                );
                options.verified_body = overlap_prefix.then_some(&head_verified);
                let bytes = RangeWriter::stream_with_digest(
                    request,
                    checksums,
                    end,
                    output,
                    whole_digest,
                    options,
                    |writer| {
                        output.check_live()?;
                        let full_bytes = (end - start) / RANGE_CHUNK_BYTES * RANGE_CHUNK_BYTES;
                        let whole = whole_digest.is_some();
                        if !whole {
                            drive.read_forward_to(
                                partition,
                                block,
                                &mut writer.buffer()?[..record_size as usize],
                            )?;
                        }
                        let batched = if record_size == BATCH_RECORD_BYTES as u64
                            && full_bytes >= MIN_FIXED_READ_BYTES
                            && let Some(batch_end) = block.checked_add(full_bytes / record_size)
                            && batch_end <= u64::from(u32::MAX)
                            && let Some(short_at) = drive.with_read_session_fixed_batches(
                                &mut variable_readback,
                                |epoch, cdb, data, timeout| {
                                    checked.try_write_at_epoch(epoch, cdb, data, timeout)
                                },
                                || Ok(output.check_live()?),
                                || {
                                    output.check_live()?;
                                    if whole {
                                        if timing.is_some() {
                                            tracked.time_body_from_position();
                                        }
                                        drive.locate_if_needed(partition, block)?;
                                    }
                                    let short_at = if !window_allowed || !body_pr_window_enabled() {
                                        writer
                                            .read_batches(|buffer| drive.read_fixed_batch(buffer))?
                                    } else {
                                        with_body_pr_window(&checked, &bracketed_read, |read| {
                                            writer.read_batches(read)
                                        })?
                                    };
                                    if short_at.is_none() && !successors.is_empty() {
                                        head_timing = Some(tracked.body_read_timing());
                                        let mut next = batch_end;
                                        let fixed_epoch = self.device.session_epoch();
                                        for index in 0..successors.len() {
                                            if output.check_live().is_err() {
                                                break;
                                            }
                                            let (preceding, remaining) = successors.split_at_mut(index);
                                            let successor = &mut remaining[0];
                                            let early_prefix_ready = preceding
                                                .first()
                                                .is_some_and(follower::Follower::early_prefix_ready);
                                            let after_vcr = || {
                                                let Some((first, outcomes)) = preceding
                                                    .first_mut()
                                                    .zip(following_outcomes.as_deref_mut())
                                                else {
                                                    return Ok(());
                                                };
                                                let sent = first.publish_early_prefix(
                                                    |follower_lease, follower_output, prefix| {
                                                        lease.publish_follower_prefix(
                                                            follower_lease,
                                                            || {
                                                                body_reader.check_device_permission()?;
                                                                if self.device.session_epoch() != fixed_epoch
                                                                    || self.device.execution_guard() != Some(session.guard)
                                                                    || self.device.medium_change_token() != medium_change
                                                                    || !self.permission.allows(owner.claim.round, Phase::Serving)
                                                                {
                                                                    return Err(TapeError::NotReady("连续读前缀设备证明变化".into()));
                                                                }
                                                                Ok(output.check_live()?)
                                                            },
                                                            || Ok(follower_output.try_send_verified(prefix)?),
                                                        )
                                                    },
                                                )?;
                                                if sent {
                                                    // An already visible prefix cannot be replayed.
                                                    outcomes[0] = Some(Ok(FollowerDelivery::PrefixInterrupted));
                                                }
                                                Ok(())
                                            };
                                            let read = follower_fault.observe(successor.read(
                                                &body_reader,
                                                owner,
                                                &tracked,
                                                partition,
                                                next,
                                                &vcr,
                                                output,
                                                check_local,
                                                |check| verify_command(check, false),
                                                early_prefix_ready.then_some(after_vcr),
                                            ));
                                            if let Err(error) = &read
                                                && let Some(outcomes) =
                                                    following_outcomes.as_deref_mut()
                                            {
                                                outcomes[index] =
                                                    Some(Err(ReadError::Lost(error.to_string())));
                                            }
                                            if let Some(lease) = successor.issued_lease() {
                                                if let Some(started) = follower_command_started {
                                                    started.set(true);
                                                }
                                                follower_fault.retain(index, lease);
                                            }
                                            read?;
                                            if successor.state != follower::ReadState::Complete {
                                                published_prefix_aborted = index == 1
                                                    && following_outcomes.as_ref().is_some_and(|outcomes| {
                                                        matches!(outcomes[0], Some(Ok(FollowerDelivery::PrefixInterrupted)))
                                                    });
                                                break;
                                            }
                                            next = successor.end;
                                            if index == 0
                                                && overlap_prefix
                                                && head_verified.load(Acquire)
                                                && following_outcomes.is_some()
                                                && successor.prepare_early_prefix().is_err()
                                            {
                                                corrupt_follower = true;
                                                break;
                                            }
                                        }
                                    }
                                    Ok(short_at)
                                },
                            )? {
                            if let Some(short_at) = short_at {
                                variable_readback = None;
                                output.check_live()?;
                                let retry = block + (short_at - start) / record_size;
                                drive.locate(partition, retry, true)?;
                                if !drive.position_matches(partition, retry)? {
                                    return Err(TapeError::NotReady(
                                        "短记录回退后的带位不符".into(),
                                    ));
                                }
                            } else {
                                let mut expected = batch_end;
                                let mut restored_short = None;
                                for (index, successor) in successors.iter().enumerate() {
                                    match successor.state {
                                        follower::ReadState::Complete => expected = successor.end,
                                        follower::ReadState::Short => {
                                            // Restore the last proved end and leave the
                                            // short request and the suffix in the FIFO.
                                            drive.locate(partition, expected, true)?;
                                            restored_short = Some(index);
                                            break;
                                        }
                                        follower::ReadState::Pending => break,
                                    }
                                }
                                if !drive.position_matches(partition, expected)? {
                                    return Err(TapeError::NotReady(
                                        "固定块批读后的带位不符".into(),
                                    ));
                                }
                                if let Some(index) = restored_short {
                                    follower_fault.release(index);
                                }
                            }
                            true
                        } else {
                            variable_readback = None;
                            false
                        };
                        if whole && !batched {
                            output.check_live()?;
                            if timing.is_some() {
                                tracked.time_body_from_position();
                            }
                            drive.locate_if_needed(partition, block)?;
                        }
                        writer.read_records(record_size as usize, |buffer| drive.read_block(buffer))
                    },
                );
                if measure {
                    log::info!(
                        "整对象流式读取计时 path={:?} bytes={} sequential_fdb_checks=0 fdb_admission_us={} pr_us={} spool_bytes=0 prefetched={} position_read_and_digest_us={}",
                        plan.path(),
                        plan.length(),
                        admission_time.as_micros(),
                        pr_time.get().as_micros(),
                        u8::from(used_prefetch),
                        stream_body_started.elapsed().as_micros(),
                    );
                }
                if let Some(timing) = timing {
                    let tape = head_timing.unwrap_or_else(|| tracked.body_read_timing());
                    log::info!(
                        "正文流水线计时 path={:?} ok={} bytes={} body_us={} read_command_span_us={} last_read_to_log_us={} first_read_us={} read_calls={} requested_bytes={} read_transport_us={} read_gap_us={} gap_pr_us={} buffer_wait_us={} buffer_empty={} chunk_hash_us={} whole_hash_us={} send_us={} buffer_hold_us={}",
                        plan.path(),
                        bytes.is_ok(),
                        plan.length(),
                        tape.elapsed().as_micros(),
                        tape.command_span().as_micros(),
                        tape.since_last_read().as_micros(),
                        tape.first_read_delay.as_micros(),
                        tape.calls,
                        tape.requested_bytes,
                        tape.read_time.as_micros(),
                        tape.read_gaps.as_micros(),
                        tape.gap_pr_time.as_micros(),
                        timing.buffer_wait_us.load(Relaxed),
                        timing.buffer_empty.load(Relaxed),
                        timing.chunk_hash_us.load(Relaxed),
                        timing.whole_hash_us.load(Relaxed),
                        timing.send_us.load(Relaxed),
                        timing.buffer_hold_us.load(Relaxed),
                    );
                }
                if corrupt_follower {
                    // Fixed-mode transfer and restoration have returned. The
                    // rejected copy may revoke its own lease during quarantine.
                    // It no longer provides proof for the independent head.
                    follower_fault.release(0);
                    let rejected = successors[0]
                        .reject_corrupt_body(
                            &ActiveMediaReader {
                                device: &checked,
                                ..body_reader
                            },
                            owner,
                        )
                        .await;
                    if let Some(outcomes) = following_outcomes.as_deref_mut() {
                        outcomes[0] = Some(Err(ReadError::Failed(rejected.to_string())));
                    }
                }
                let bytes = match bytes {
                    Err(TapeError::ReadIntegrity(reason)) => {
                        return Err(self.reject_read_integrity(authority, &source, reason).await);
                    }
                    Err(error @ TapeError::Io(_)) => {
                        lease.check()?;
                        return Err(error);
                    }
                    result => result?,
                };
                (SessionBody::Streamed, Some(bytes))
            }
            (None, None, Some(file)) => {
                let mut range_checksums = RangeChecksumBuilder::new(&plan);
                let trusted = if range_checksums.is_some()
                    && let Ok(Some(checksums)) = self
                        .catalog
                        .read_range_checksums(binding, 0, plan.length())
                        .await
                {
                    range_checksums = None;
                    Some(checksums)
                } else {
                    None
                };
                let mut writer = DigestingFile {
                    file,
                    remaining: source.copy().size,
                    digest: ReadDigest::Sha256(Sha256::new()),
                    range_checksums,
                    timing: measure.then(BodyWriteTiming::default),
                };
                let trusted = trusted.as_ref().filter(|_| body_pr_window_enabled());
                let buffer_wait = match whole::read_whole_body(
                    &checked,
                    &session.label,
                    &plan,
                    &mut writer,
                    &bracketed_read,
                    trusted,
                ) {
                    Err(TapeError::ReadIntegrity(reason)) => {
                        return Err(self.reject_read_integrity(authority, &source, reason).await);
                    }
                    result => result?,
                };
                let ReadDigest::Sha256(hash) = writer.digest else {
                    unreachable!("SHA-only sequential body proof")
                };
                if writer.remaining != 0
                    || ContentDigest::Sha256(hash.finalize().into()) != source.copy().content_digest
                {
                    return Err(self
                        .reject_read_integrity(authority, &source, "顺序读正文长度或 SHA-256 不符")
                        .await);
                }
                collector = writer.range_checksums;
                if let Some(timing) = writer.timing {
                    log::info!(
                        "正文读取计时 path={:?} bytes={} sequential_fdb_checks=0 fdb_admission_us={} pr_us={} spool_us={} digest_us={} buffer_wait_us={}",
                        plan.path(),
                        plan.length(),
                        admission_time.as_micros(),
                        pr_time.get().as_micros(),
                        timing.spool.as_micros(),
                        timing.digest.as_micros(),
                        buffer_wait.as_micros(),
                    );
                }
                writer.file.rewind()?;
                (SessionBody::File(writer.file), None)
            }
            _ => unreachable!("checked read output"),
        };
        if let Some((_, output)) = range
            && let Err(error) = output.wait_to_complete()
        {
            lease.check()?;
            return Err(error.into());
        }
        let completion_started = Instant::now();
        checked.verify_proof()?;
        // All expected position changes have ended. The final catalog and
        // reservation checks must preserve the device observations just proved.
        let finished_epoch = self.device.session_epoch();
        if let (Some((_, output)), Some(last)) = (range, &mut last_frame)
            && whole_digest.is_some()
            && last.len() as u64 == plan.length()
            && last.len() > RANGE_CHUNK_BYTES as usize
        {
            // This sole response frame holds the verified whole object.
            // Reserve the terminal checksum block for the closing proofs.
            let prefix = last.split_to(last.len() - RANGE_CHUNK_BYTES as usize);
            let prefix_len = prefix.len();
            lease.publish_frame(|| {
                body_reader.check_device_permission()?;
                if self.device.session_epoch() != finished_epoch
                    || self.device.medium_change_token() != medium_change
                {
                    return Err(TapeError::NotReady("单批整读的介质证明已变化".into()));
                }
                Ok(output.try_send_verified(prefix)?)
            })?;
            log::debug!(
                "单批整读已发布校验前缀 path={:?} bytes={prefix_len}",
                plan.path()
            );
        }
        if let ReadTarget::LoadedDrive(path, owner, Some(object)) = target
            && whole_digest.is_some()
            && !matches!(
                source.copy().origin,
                crate::managed_catalog::CopyOrigin::DeferredBody { .. }
            )
        {
            body_reader
                .verify_closing_loaded_whole_read(owner, path, object, &source, head)
                .await?;
        } else {
            let final_source = target.resolve(&body_reader).await?;
            let final_head = self
                .catalog
                .active_loaded_volume_head_with_fence(
                    self.serial,
                    &source.placement().barcode,
                    self.route,
                    fence,
                )
                .await
                .map_err(|e| TapeError::Catalog(e.to_string()))?;
            if final_source.as_ref() != Some(&source) || final_head != Some(head) {
                return Err(TapeError::Catalog("顺序读期间原文件或卷头改变".into()));
            }
        }
        if !omit_vcr {
            let mam = Mam::with_partition(&checked, 0);
            let after_vcr = finish_vcr(
                if list_vcr {
                    mam.read_vcr_from_attribute_list()?
                } else {
                    mam.read_vcr()?
                },
                &vcr,
            )?;
            if !list_vcr {
                session.vcr = after_vcr.to_vec();
            }
        }
        checked.verify_proof()?;
        let same_medium = self.device.medium_change_token() == medium_change;
        if range.is_some() && medium_change.is_some() && !same_medium {
            return Err(TapeError::NotReady("顺序读的共享介质变化证明失效".into()));
        }
        if self.device.session_epoch() != finished_epoch {
            return Err(TapeError::NotReady("顺序读结清期间设备代次改变".into()));
        }
        // LOCATE and expected filemarks used by this serialized read may
        // advance the epoch; only this successfully checked read renews it.
        session.epoch =
            finished_epoch.ok_or_else(|| TapeError::NotReady("顺序读设备代次不可确认".into()))?;
        session.medium_change = medium_change.filter(|_| same_session_medium && same_medium);
        session.last_range =
            if whole_digest.is_none() && (session.medium_change.is_some() || list_vcr) {
                range.map(|(request, _)| request)
            } else {
                None
            };
        session.whole_list_anchor = whole_digest.is_some()
            && !empty
            && list_vcr
            && plan.length().is_multiple_of(RANGE_CHUNK_BYTES);
        if session.whole_list_anchor
            && same_session_medium
            && same_medium
            && !reservation.uses_legacy()
        {
            // Legacy PR is negotiated per read and its capability rejection
            // would invalidate a mode witness again on the next attempt.
            session.variable_readback = variable_readback;
        }
        if let Some(collector) = collector
            && let Err(error) = self
                .catalog
                .record_range_checksums(self.serial, self.route, fence, binding, collector)
                .await
        {
            log::warn!("登记可重建的范围摘要失败: {error}");
        }
        if measure && whole_digest.is_some() {
            log::info!(
                "整对象最终校验通过 path={:?} bytes={} finish_us={}",
                plan.path(),
                plan.length(),
                completion_started.elapsed().as_micros(),
            );
        }
        if let (Some((_, output)), Some(last)) = (range, last_frame) {
            lease.publish_frame(|| {
                body_reader.check_device_permission()?;
                Ok(output.try_send_verified(last)?)
            })?;
        }
        // A confirmed short READ can restore position and complete the head.
        // It cannot make a provisionally sent follower body complete.
        if published_prefix_aborted || corrupt_follower {
            return Ok(Some(body));
        }
        if let Some(outcomes) = following_outcomes {
            for (index, successor) in successors.into_iter().enumerate() {
                if successor.state != follower::ReadState::Complete {
                    break;
                }
                follower_fault.release(index);
                let outcome = successor
                    .deliver(&body_reader, &session, owner, &tracked, |check| {
                        verify_command(check, false)
                    })
                    .await;
                let success = matches!(outcome, Ok(FollowerDelivery::Complete));
                outcomes[index] = Some(outcome);
                if !success {
                    return Ok(Some(body));
                }
            }
        }
        // Only this completed, version-bound read with fresh VCR checks
        // may bridge an already observed checkpoint-only read turn.
        session.checkpoint_read_start = if !omit_vcr
            && matches!(target, ReadTarget::LoadedDrive(_, _, Some(_)))
            && (range.is_none() || whole_digest.is_some())
            && !empty
        {
            epoch
        } else {
            None
        };
        // Never refresh a previous label on another handle, or use a
        // partial/empty transfer as the final read proof for an unload.
        if !same_session_medium
            || !same_medium
            || plan.length() == 0
            || (range.is_some() && whole_digest.is_none())
            || session.home_handle != self.device.guarded_handle_id()
        {
            session.home_handle = None;
        }
        *saved = Some(session);
        Ok(Some(body))
    }
}

#[cfg(test)]
mod vcr_tests {
    use super::*;
    use bytes::Bytes;
    use std::cell::RefCell;

    #[test]
    fn cached_mode_switch_rechecks_the_epoch_after_legacy_pr_fallback() {
        use crate::daemon::executor::monitor::Tracked;
        use crate::scsi::cdb::opcode::{MODE_SELECT_10, MODE_SENSE_10, PERSISTENT_RESERVE_IN};
        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction, SimCartridge, SimLibrary};
        use crate::scsi::reservation::{ReadHolderCheck, fence};

        for (sense_key, asc) in [(6, 0x29), (0, 0)] {
            let library = SimLibrary::new(1, 1, 1);
            library
                .insert_cartridge(SimCartridge::blank("MODELTO8", 8 << 30), 0)
                .unwrap();
            library.load_into_drive("MODELTO8", 0).unwrap();
            let device = library.drive(0);
            let key = ReservationKey::new(1, 6);
            fence(&device, key).unwrap();
            let tracked = Tracked::new(&device, "test_read_mode");
            let holder = ReadHolderCheck::default();
            let checked = Guard::new(&tracked, || {
                if tracked.error().is_some() {
                    return Err(TapeError::NotReady("模拟读设备异常".into()));
                }
                holder.verify(&tracked, key, || Ok(()))
            });
            let drive = TapeDrive::new(&checked);
            let mut saved = None;
            let fixed = |proof: &mut Option<VariableBlockReadback>| {
                drive.with_read_session_fixed_batches(
                    proof,
                    |epoch, cdb, data, timeout| {
                        checked.try_write_at_epoch(epoch, cdb, data, timeout)
                    },
                    || Ok(()),
                    || Ok(7),
                )
            };
            let mode_commands = |from| {
                device.command_log()[from..]
                    .iter()
                    .copied()
                    .filter(|&op| op == MODE_SENSE_10 || op == MODE_SELECT_10)
                    .collect::<Vec<_>>()
            };

            let initial = device.command_log().len();
            assert_eq!(fixed(&mut saved).unwrap(), Some(7));
            assert_eq!(
                mode_commands(initial),
                &[
                    MODE_SENSE_10,
                    MODE_SELECT_10,
                    MODE_SENSE_10,
                    MODE_SELECT_10,
                    MODE_SENSE_10
                ]
            );
            let current = device.command_log().len();
            assert_eq!(fixed(&mut saved).unwrap(), Some(7));
            assert_eq!(
                mode_commands(current),
                &[MODE_SELECT_10, MODE_SENSE_10, MODE_SELECT_10, MODE_SENSE_10]
            );

            let stale = device.command_log().len();
            device.inject(Fault {
                opcode: PERSISTENT_RESERVE_IN,
                action: FaultAction::CheckCondition {
                    sense_key: 5,
                    asc: 0x24,
                    ascq: 0,
                },
                after: 0,
                remaining: 1,
            });
            assert_eq!(fixed(&mut saved).unwrap(), Some(7));
            assert_eq!(
                mode_commands(stale),
                &[
                    MODE_SENSE_10,
                    MODE_SELECT_10,
                    MODE_SENSE_10,
                    MODE_SELECT_10,
                    MODE_SENSE_10
                ]
            );
            assert!(tracked.error().is_none());
            assert!(holder.uses_legacy());

            let reset = device.command_log().len();
            device.inject(Fault {
                opcode: MODE_SELECT_10,
                action: FaultAction::CheckCondition {
                    sense_key,
                    asc,
                    ascq: 0,
                },
                after: 0,
                remaining: 1,
            });
            let error = fixed(&mut saved).unwrap_err();
            assert!(
                matches!(error, TapeError::ScsiCommand { status: 2, sense_key: key, asc: code, .. } if key == sense_key && code == asc)
            );
            assert_eq!(
                &device.command_log()[reset..],
                &[PERSISTENT_RESERVE_IN, PERSISTENT_RESERVE_IN, MODE_SELECT_10]
            );
            assert!(saved.is_none());
            if sense_key == 6 {
                // A reset loses ownership. The read reports the original
                // sense without assigning the incident to the medium monitor.
                assert!(tracked.error().is_none());
            } else {
                assert_eq!(tracked.error().unwrap().cdb[0], MODE_SELECT_10);
            }
            let fenced = device.command_log().len();
            assert!(fixed(&mut saved).is_err());
            assert_eq!(device.command_log().len(), fenced);
        }
    }

    fn mounted_reader() -> (
        crate::scsi::onboarding_test_fixture::SimLibrary,
        crate::scsi::onboarding_test_fixture::SimTransport,
        ReadSession,
        crate::ltfs::volume::CommittedIndexConstruct,
    ) {
        use crate::ltfs::mkltfs::{MkltfsOptions, mkltfs};
        use crate::ltfs::volume::LtfsVolume;
        use crate::managed_catalog::PreparedLibraryRoute;
        use crate::scsi::onboarding_test_fixture::{SimCartridge, SimLibrary};

        let lib = SimLibrary::new(1, 1, 1);
        lib.insert_cartridge(SimCartridge::blank("APPENDL8", 8 << 30), 0)
            .unwrap();
        lib.load_into_drive("APPENDL8", 0).unwrap();
        let device = lib.drive(0);
        device.fixture_set_execution_guard(Some((4, 3)));
        mkltfs(&device, &MkltfsOptions::default()).unwrap();
        // Like the real cartridge, begin the MAM list at the initialization count.
        assert!(lib.with_cartridge_mut("APPENDL8", |tape| {
            tape.mam
                .insert((0, 0x0007), (0, 1u32.to_be_bytes().to_vec()));
        }));
        let original = LtfsVolume::mount(&device).unwrap();
        let index = original.committed_index_construct().into();
        let head = ActiveLoadedVolumeHead {
            volume_id: original.label().volume_uuid,
            pool_id: Uuid::from_u128(2),
            index,
            policy_revision: 1,
            online: true,
            blacklisted: false,
        };
        let route = ActiveLibraryRoute {
            route: PreparedLibraryRoute {
                namespace: Uuid::from_u128(1),
                revision: 1,
            },
            frozen_index: 1,
            certificate_sha256: [1; 32],
            initial_owner_epoch: 1,
        };
        let key = ReservationKey::new(1, 4);
        let vcr = Mam::with_partition(&device, 0).read_vcr().unwrap().unwrap();
        let session = ReadSession {
            device: device.identity().into(),
            route,
            key,
            guard: device.execution_guard().unwrap(),
            epoch: device.session_epoch().unwrap(),
            medium_change: device.medium_change_token(),
            home_handle: device.guarded_handle_id(),
            last_range: None,
            whole_list_anchor: false,
            variable_readback: None,
            vcr: vcr.to_vec(),
            label: original.label().clone(),
            head,
            checkpoint_read_start: None,
        };
        let committed = original.committed_index_construct();
        drop(original);
        (lib, device, session, committed)
    }

    #[test]
    fn home_after_read_requires_the_original_session_and_live_medium_evidence() {
        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
        let (_lib, device, mut session, _) = mounted_reader();
        let (route, key, head) = (session.route, session.key, session.head);
        let vcr = session.vcr.clone();
        let start = device.command_log().len();
        let (proven, proof) = session
            .home_head(&device, route, key, head.volume_id, head.policy_revision)
            .unwrap()
            .unwrap();
        assert_eq!(proven, head);
        proof.verify_dispatch(&device).unwrap();
        assert_eq!(&device.command_log()[start..], &[0x8c, 0x8c]);
        let start = device.command_log().len();
        assert!(
            session
                .home_head(
                    &device,
                    route,
                    ReservationKey::new(1, 5),
                    head.volume_id,
                    head.policy_revision
                )
                .unwrap()
                .is_none()
        );
        assert!(
            session
                .home_head(&device, route, key, Uuid::nil(), head.policy_revision)
                .unwrap()
                .is_none()
        );
        assert!(
            session
                .home_head(
                    &device,
                    route,
                    key,
                    head.volume_id,
                    head.policy_revision + 1
                )
                .unwrap()
                .is_none()
        );
        session.home_handle = Some(Uuid::new_v4());
        assert!(
            session
                .home_head(&device, route, key, head.volume_id, head.policy_revision)
                .unwrap()
                .is_none()
        );
        session.home_handle = None;
        assert!(
            session
                .home_head(&device, route, key, head.volume_id, head.policy_revision)
                .unwrap()
                .is_none()
        );
        session.home_handle = device.guarded_handle_id();
        assert_eq!(device.command_log().len(), start);
        session.head.index.generation += 1;
        assert!(
            session
                .home_head(&device, route, key, head.volume_id, head.policy_revision)
                .unwrap()
                .is_none()
        );
        session.head = head;
        session.vcr = vec![0x7f; 4];
        assert!(
            session
                .home_head(&device, route, key, head.volume_id, head.policy_revision)
                .unwrap()
                .is_none()
        );
        session.vcr = vcr;
        device.inject(Fault {
            opcode: 0x8c,
            action: FaultAction::CheckCondition {
                sense_key: 6,
                asc: 0x28,
                ascq: 0,
            },
            after: 0,
            remaining: 1,
        });
        let start = device.command_log().len();
        assert!(
            session
                .home_head(&device, route, key, head.volume_id, head.policy_revision)
                .is_err()
        );
        assert_eq!(&device.command_log()[start..], &[0x8c]);
        assert!(
            session
                .home_head(&device, route, key, head.volume_id, head.policy_revision)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn home_proof_rechecks_medium_and_lane_after_final_pr_without_motion() {
        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
        for action in [
            FaultAction::InvalidateMediumEvidence,
            FaultAction::InvalidateGuardedLane,
        ] {
            let (_lib, device, session, _) = mounted_reader();
            let (_, proof) = session
                .home_head(
                    &device,
                    session.route,
                    session.key,
                    session.head.volume_id,
                    session.head.policy_revision,
                )
                .unwrap()
                .unwrap();
            let _lane = proof.pin(&device).unwrap();
            let start = device.command_log().len();
            device.inject(Fault {
                opcode: 0x5e,
                action,
                after: 0,
                remaining: 1,
            });
            let cdb = crate::scsi::cdb::persistent_reserve_in(0, 1024);
            device
                .execute_read(&cdb, &mut [0; 1024], 1000)
                .unwrap()
                .require_good()
                .unwrap();
            assert!(proof.verify_dispatch(&device).is_err());
            assert_eq!(&device.command_log()[start..], &[0x5e]);
        }
    }

    #[test]
    fn first_append_recovers_the_current_tail_and_fences_unit_attention_before_write() {
        use crate::ltfs::volume::LtfsVolume;
        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
        let (lib, device, mut session, committed) = mounted_reader();
        let (route, key, head) = (session.route, session.key, session.head);
        assert!(
            session
                .label_for_append(&device, route, key, head)
                .unwrap()
                .is_some()
        );
        assert!(lib.with_cartridge_mut("APPENDL8", |tape| tape.vcr += 1));
        assert!(!session.append_medium_matches(&device).unwrap());

        // A subsequent verified read can establish a new witness.
        session.vcr = Mam::with_partition(&device, 0)
            .read_vcr()
            .unwrap()
            .unwrap()
            .to_vec();
        session.epoch = device.session_epoch().unwrap();
        session.medium_change = device.medium_change_token();
        let guarded = Guard::new_bracketed_read(&device, || Ok(()));
        let label = session
            .label_for_append(&guarded, route, key, head)
            .unwrap()
            .unwrap();
        let mut volume = LtfsVolume::mount_after_verified_read(&guarded, label.clone()).unwrap();
        assert_eq!(volume.committed_index_construct(), committed);
        assert!(volume.writable());
        assert!(session.append_medium_matches(&guarded).unwrap());
        guarded.verify_proof().unwrap();

        // Device reports a medium change after the final proof, before WRITE.
        device.inject(Fault {
            opcode: 0x34,
            action: FaultAction::CheckCondition {
                sense_key: 6,
                asc: 0x28,
                ascq: 0,
            },
            after: 0,
            remaining: 1,
        });
        let start = device.command_log().len();
        assert!(volume.append_bytes("/blocked", b"unwritten").is_err());
        assert_eq!(&device.command_log()[start..], &[0x34]);
        assert!(guarded.verify_proof().is_err());
    }

    #[test]
    fn fixed_tail_requires_the_requested_bytes_to_end_on_a_chunk_boundary() {
        let length = 2 * MIN_FIXED_READ_BYTES;
        let aligned = RangeRequest {
            file: Uuid::nil(),
            version: 1,
            start: MIN_FIXED_READ_BYTES,
            end: length,
        };
        assert!(is_fixed_tail(aligned, length));
        assert!(!is_fixed_tail(
            RangeRequest {
                start: aligned.start - 1,
                ..aligned
            },
            length
        ));
        assert!(!is_fixed_tail(
            RangeRequest {
                end: length - 1,
                ..aligned
            },
            length - 1
        ));
        assert!(!is_fixed_tail(
            RangeRequest {
                end: length - RANGE_CHUNK_BYTES,
                ..aligned
            },
            length
        ));
        assert!(!is_fixed_tail(
            RangeRequest {
                start: aligned.start + RANGE_CHUNK_BYTES,
                ..aligned
            },
            length
        ));
    }

    #[test]
    fn direct_anchor_then_list_only_whole_read() {
        let trace = RefCell::new(Vec::new());
        let anchor = Bytes::from_static(&[0, 0, 0, 7]);
        let first = start_vcr(
            None,
            false,
            true,
            || {
                trace.borrow_mut().push("list");
                Ok(Some(anchor.clone()))
            },
            || {
                trace.borrow_mut().push("direct");
                Ok(Some(anchor.clone()))
            },
            || true,
        )
        .unwrap();
        assert_eq!(*trace.borrow(), ["list", "direct"]);
        assert!(first.list);
        assert_eq!(
            finish_vcr(Some(anchor.clone()), first.value.as_ref().unwrap()).unwrap(),
            anchor
        );
        trace.borrow_mut().clear();
        let next = start_vcr(
            first.value.as_deref(),
            false,
            true,
            || {
                trace.borrow_mut().push("list");
                Ok(Some(anchor.clone()))
            },
            || panic!("verified continuation must use list"),
            || true,
        )
        .unwrap();
        assert!(next.retain_previous && next.list);
        assert_eq!(*trace.borrow(), ["list"]);
        assert_eq!(
            finish_vcr(Some(anchor.clone()), next.value.as_ref().unwrap()).unwrap(),
            anchor
        );
        assert!(finish_vcr(Some(Bytes::from_static(&[8])), &anchor).is_err());
        assert!(finish_vcr(None, &anchor).is_err());
    }

    #[test]
    fn invalid_list_or_epoch_requires_direct_anchor_and_drops_session() {
        let anchor = [7];
        for (listed, epoch) in [
            (None, true),
            (Some(Bytes::from_static(&[8])), true),
            (Some(Bytes::from_static(&[0])), true),
            (Some(Bytes::from_static(&[7])), false),
        ] {
            let trace = RefCell::new(Vec::new());
            let next = start_vcr(
                Some(&anchor),
                false,
                true,
                || {
                    trace.borrow_mut().push("list");
                    Ok(listed.clone())
                },
                || {
                    trace.borrow_mut().push("direct");
                    Ok(Some(Bytes::from_static(&[9])))
                },
                || epoch,
            )
            .unwrap();
            assert_eq!(*trace.borrow(), ["list", "direct"]);
            assert!(!next.retain_previous && !next.list);
            assert_eq!(next.value.as_deref(), Some(&[9][..]));
        }
        assert!(
            start_vcr(
                Some(&anchor),
                false,
                true,
                || Err(TapeError::NotReady("device reset".into())),
                || panic!("transport error must propagate"),
                || true,
            )
            .is_err()
        );
    }

    #[test]
    fn no_anchor_or_shared_range_uses_existing_modes() {
        let direct = start_vcr(
            None,
            false,
            false,
            || panic!("no list probe"),
            || Ok(Some(Bytes::from_static(&[7]))),
            || true,
        )
        .unwrap();
        assert!(!direct.list);
        let shared_range = start_vcr(
            Some(&[7]),
            true,
            false,
            || panic!("same-file shared medium range omits list"),
            || panic!("same-file shared medium range omits direct"),
            || true,
        )
        .unwrap();
        assert!(shared_range.retain_previous && !shared_range.list);
        assert_eq!(shared_range.value.as_deref(), Some(&[7][..]));
    }
}
