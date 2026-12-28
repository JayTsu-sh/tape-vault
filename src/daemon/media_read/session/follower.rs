//! An already queued successor of an eligible whole GET or tail Range. The original
//! executor owns its output and only removes it after independent delivery.
use super::*;
use crate::daemon::executor::{ExecRequest, LoadedRead, ReadError};
use crate::managed_catalog::RangeChecksums;
use crate::scsi::buffer::TransferBuffer;
use bytes::Bytes;
use std::cell::RefCell;

pub(super) const LENGTH: u64 = MIN_FIXED_READ_BYTES;
const TERMINAL_BYTES: usize = 64 << 10;
const _: () = assert!(TERMINAL_BYTES < LENGTH as usize);

// Each command guard has its own lease. Finished transfers retain their
// authority until guarded delivery or recovery ends the shared turn.
#[derive(Default)]
pub(super) struct SharedFault {
    lost: Cell<bool>,
    retained: RefCell<[Option<Arc<lease::ReadDeadline>>; MAX_FOLLOWING_READS]>,
}

impl SharedFault {
    pub(super) fn check(&self) -> Result<()> {
        if self.lost.get() {
            return Err(TapeError::NotReady("连续读设备命令需重新隔离核验".into()));
        }
        for proof in self.retained.borrow().iter().flatten() {
            self.observe(proof.check(Instant::now()))?;
        }
        Ok(())
    }

    pub(super) fn retain(&self, index: usize, lease: &ReadLease) {
        self.retained.borrow_mut()[index] = Some(lease.deadline_proof());
    }

    pub(super) fn release(&self, index: usize) {
        self.retained.borrow_mut()[index] = None;
    }

    pub(super) fn observe<T>(&self, result: Result<T>) -> Result<T> {
        if result.is_err() {
            self.lost.set(true);
        }
        result
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadState {
    Pending,
    Complete,
    Short,
}

enum FollowerBody {
    Unverified(TransferBuffer),
    Verified(Bytes),
    PrefixSent(Bytes),
}

pub(super) struct Follower<'a> {
    path: &'a [u8],
    object: (Uuid, u64),
    source: ActiveReadSource,
    checksums: RangeChecksums,
    lease: Option<ReadLease>,
    batch_bytes: usize,
    output: &'a RangeOutput,
    body: Option<FollowerBody>,
    pub(super) end: u64,
    pub(super) state: ReadState,
}

impl<'a> Follower<'a> {
    pub(super) async fn prepare(
        reader: &ActiveMediaReader<'_>,
        request: &'a ExecRequest,
        owner: &'a DriveReadOwner,
        session: &ReadSession,
        next: u64,
        queued_plans: &mut Vec<VerifiedPhysicalPlan>,
    ) -> Option<Self> {
        let ExecRequest::FdbStreamLoaded {
            target:
                LoadedRead::File {
                    path,
                    pool,
                    object: Some(object),
                },
            owner: claim,
            request:
                StreamReadRequest::Whole {
                    object: Some(expected),
                    length,
                },
            output,
            prepared,
            ..
        } = request
        else {
            return None;
        };
        let batch_bytes = crate::daemon::media_read::range::buffer_bytes(true, LENGTH);
        if batch_bytes > 4 * 1024 * 1024
            || prepared.is_some()
            || *claim != (owner.claim.round, owner.volume)
            || *pool != session.head.pool_id
            || object != expected
            || *length != LENGTH
            || output.check_live().is_err()
        {
            return None;
        }
        reader
            .catalog
            .drive_ha_admitting(reader.serial, reader.route)
            .await
            .ok()?;
        let source = reader
            .catalog
            .resolve_active_read_source_for_drive(
                reader.serial,
                path.as_bytes(),
                reader.route,
                owner,
            )
            .await
            .ok()??;
        let metadata = source.metadata();
        if (metadata.id, metadata.head.version) != *object {
            return None;
        }
        if source.placement().pool_id != *pool
            || source.copy().size != LENGTH
            || source.copy().media.is_some()
            || matches!(
                source.copy().origin,
                crate::managed_catalog::CopyOrigin::DeferredBody { .. }
            )
            || source.needs_marker_upgrade()
            || !matches!(source.copy().content_digest, ContentDigest::Sha256(_))
        {
            return None;
        }
        let binding = source.layout_binding()?;
        let (plan, checksums, head) = tokio::join!(
            async {
                if let Some(plan) = source
                    .take_queued_body_plan(reader.catalog, queued_plans)
                    .await?
                {
                    return Ok((Some(plan), true));
                }
                source
                    .prepare_inline_body_plan(reader.catalog, reader.storage.index_bytes)
                    .await
                    .map(|plan| (plan, false))
            },
            reader.catalog.read_range_checksums(binding, 0, LENGTH),
            reader.catalog.active_loaded_volume_head_with_fence(
                reader.serial,
                &source.placement().barcode,
                reader.route,
                ReadCatalogFence::Drive(owner),
            )
        );
        let (plan, reused) = plan.ok()?;
        let plan = plan?;
        let checksums = checksums.ok()??;
        if head.ok()?? != session.head
            || session.head.index.generation < source.source.generation
            || (session.head.index.generation == source.source.generation
                && session.head.index != source.source)
            || plan.uid() != source.copy().ltfs_file_uid
            || plan.volume() != owner.volume
            || plan.block_size() != session.label.blocksize
            || plan.partitions() != [session.label.index_partition, session.label.data_partition]
            || plan.block_size() as usize != BATCH_RECORD_BYTES
            || plan.length() != LENGTH
            || checksums.first_offset != 0
            || checksums.digests.len() as u64 != LENGTH / RANGE_CHUNK_BYTES
        {
            return None;
        }
        let mut extents = plan.extents();
        let extent = extents.next()?.ok()?;
        if extents.next().is_some()
            || extent.partition != session.label.data_partition
            || extent.start_block != next
            || extent.file_offset != 0
            || extent.byte_offset != 0
            || extent.byte_count != LENGTH
        {
            return None;
        }
        let end = next.checked_add(LENGTH / BATCH_RECORD_BYTES as u64)?;
        if end > u64::from(u32::MAX) {
            return None;
        }
        if reused {
            log::debug!(
                target: "tape_rs::daemon::drive::ordered",
                "连续固定块复用排序布局 file={}",
                object.0
            );
        }
        Some(Self {
            path: path.as_bytes(),
            object: *object,
            source,
            checksums,
            lease: None,
            batch_bytes,
            output,
            body: Some(FollowerBody::Unverified(
                TransferBuffer::try_new(LENGTH as usize).ok()?,
            )),
            end,
            state: ReadState::Pending,
        })
    }

    /// Only the drive thread calls this, under the head's original guarded
    /// fixed-mode turn. The successor must also hold its own live read lease.
    pub(super) fn read(
        &mut self,
        reader: &ActiveMediaReader<'_>,
        owner: &DriveReadOwner,
        device: &dyn ScsiTransport,
        partition: u8,
        next: u64,
        vcr: &[u8],
        head_output: &RangeOutput,
        head_check: impl Fn() -> Result<()>,
        verify: impl Fn(&dyn Fn() -> Result<()>) -> Result<()>,
        after_vcr: Option<impl FnOnce() -> Result<()>>,
    ) -> Result<()> {
        if self.output.check_live().is_err() {
            return Ok(());
        }
        let Some(binding) = self.source.layout_binding() else {
            return Ok(());
        };
        // Initial lease acquisition retains the ordinary FDB timeout. It
        // happens only when the exact physical successor is about to read.
        let Ok(lease) = reader.start_loaded_read_lease(owner, binding, Some(self.output)) else {
            return Ok(());
        };
        if head_output.check_live().is_err() || self.output.check_live().is_err() {
            return Ok(());
        }
        self.lease = Some(lease);
        let lease = self.lease.as_ref().expect("follower lease");
        let check = || {
            head_check()?;
            lease.check()?;
            self.output.check_live()?;
            reader.check_device_permission()
        };
        let guard = Guard::new(device, || verify(&check));
        let drive = TapeDrive::new(&guard);
        if !drive.position_matches(partition, next)? {
            return Err(TapeError::NotReady("连续读前一对象末块位置不符".into()));
        }
        finish_vcr(
            Mam::with_partition(&guard, 0).read_vcr_from_attribute_list()?,
            vcr,
        )?;
        // The existing command guard has checked the device before and after
        // READ ATTRIBUTE. The continuation may use that observation locally.
        if let Some(after_vcr) = after_vcr {
            after_vcr()?;
            if head_output.check_live().is_err() || self.output.check_live().is_err() {
                return Ok(());
            }
        }
        // A separate follower guard owns every PR/path and post-CDB lease
        // check. Only a confirmed short transfer remains queued. An
        // unexpected command error invalidates both command guards.
        self.state = ReadState::Short;
        let Some(FollowerBody::Unverified(buffer)) = self.body.as_mut() else {
            unreachable!("follower buffer before READ");
        };
        if read_batches(buffer.as_mut_slice(), self.batch_bytes, |buffer| {
            drive.read_fixed_batch(buffer)
        })? {
            guard.verify_proof()?;
            self.state = ReadState::Complete;
        }
        Ok(())
    }

    pub(super) fn issued_lease(&self) -> Option<&ReadLease> {
        self.lease.as_ref()
    }

    /// Verify before the next follower's existing media and reservation checks.
    pub(super) fn prepare_early_prefix(&mut self) -> Result<()> {
        if self.output.check_live().is_err() {
            return Ok(());
        }
        let Some(FollowerBody::Unverified(buffer)) = self.body.as_ref() else {
            return Ok(());
        };
        let ContentDigest::Sha256(expected) = self.source.copy().content_digest else {
            return Err(TapeError::ReadIntegrity("连续读缺少整体摘要"));
        };
        if !matches_payload(buffer.as_slice(), expected, &self.checksums) {
            return Err(TapeError::ReadIntegrity("连续读正文摘要不符"));
        }
        let Some(FollowerBody::Unverified(buffer)) = self.body.take() else {
            unreachable!("validated follower buffer");
        };
        self.body = Some(FollowerBody::Verified(Bytes::from_owner(buffer)));
        Ok(())
    }

    pub(super) fn early_prefix_ready(&self) -> bool {
        matches!(self.body, Some(FollowerBody::Verified(_)))
    }

    pub(super) fn publish_early_prefix(
        &mut self,
        publish: impl FnOnce(&ReadLease, &RangeOutput, Bytes) -> Result<()>,
    ) -> Result<bool> {
        let Some(FollowerBody::Verified(verified)) = self.body.as_ref() else {
            return Ok(false);
        };
        let lease = self.lease.as_ref().expect("read follower lease");
        let split = verified.len() - TERMINAL_BYTES;
        match publish(lease, self.output, verified.slice(..split)) {
            Ok(()) => {
                self.body = Some(FollowerBody::PrefixSent(verified.slice(split..)));
                log::debug!(
                    target: "tape_rs::daemon::drive::ordered",
                    "连续固定块提前交付已核验前缀 file={}",
                    self.object.0
                );
                Ok(true)
            }
            Err(TapeError::Io(ref error)) if error.kind() == std::io::ErrorKind::BrokenPipe => {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) async fn reject_corrupt_body(
        &self,
        reader: &ActiveMediaReader<'_>,
        owner: &DriveReadOwner,
    ) -> TapeError {
        reader
            .reject_read_integrity(
                ReadAuthority::LoadedDrive(owner),
                &self.source,
                "连续读正文摘要不符",
            )
            .await
    }

    /// This point is reached only after restored block mode and the head's
    /// successful final frame. A verified follower prefix may leave before
    /// its closing checks, while its terminal frame remains withheld.
    pub(super) async fn deliver(
        mut self,
        reader: &ActiveMediaReader<'_>,
        session: &ReadSession,
        owner: &DriveReadOwner,
        device: &dyn ScsiTransport,
        verify: impl Fn(&dyn Fn() -> Result<()>) -> Result<()>,
    ) -> std::result::Result<FollowerDelivery, ReadError> {
        let body = self.body.take().expect("completed follower body");
        let lease = self.lease.as_ref().expect("completed follower lease");
        let check = || {
            lease.check()?;
            reader.check_device_permission()
        };
        let binding = || {
            reader.check_device_permission()?;
            if !reader.permission.allows(owner.claim.round, Phase::Serving)
                || reader.device.session_epoch() != Some(session.epoch)
                || reader.device.execution_guard() != Some(session.guard)
                || reader.device.medium_change_token() != session.medium_change
            {
                return Err(TapeError::NotReady("连续读设备证明变化".into()));
            }
            Ok(())
        };
        let guard = Guard::new(device, || verify(&check));
        let qualified = ActiveMediaReader {
            device: &guard,
            ..*reader
        };
        let result = async {
            check()?;
            if self.output.receiver_closed() {
                binding()?;
                return Ok(FollowerDelivery::ReceiverClosed);
            }
            if let FollowerBody::Unverified(buffer) = &body {
                let ContentDigest::Sha256(expected) = self.source.copy().content_digest else {
                    return Err(TapeError::ReadIntegrity("连续读缺少整体摘要"));
                };
                if !matches_payload(buffer.as_slice(), expected, &self.checksums) {
                    return Err(self.reject_corrupt_body(&qualified, owner).await);
                }
            }
            guard.verify_proof()?;
            let publish = |output: &RangeOutput, frame| {
                lease.publish_frame(|| {
                    binding()?;
                    Ok(output.try_send_verified(frame)?)
                })
            };
            let closing_proof = async {
                qualified
                    .verify_closing_loaded_whole_read(
                        owner,
                        self.path,
                        self.object,
                        &self.source,
                        session.head,
                    )
                    .await?;
                finish_vcr(
                    Mam::with_partition(&guard, 0).read_vcr_from_attribute_list()?,
                    &session.vcr,
                )?;
                guard.verify_proof()
            };
            let delivery = match body {
                FollowerBody::Verified(bytes) => {
                    publish_verified_follower(self.output, bytes, publish, closing_proof).await?
                }
                FollowerBody::PrefixSent(terminal) => {
                    publish_follower_terminal(self.output, terminal, publish, closing_proof).await?
                }
                FollowerBody::Unverified(buffer) => {
                    publish_verified_follower(
                        self.output,
                        Bytes::from_owner(buffer),
                        publish,
                        closing_proof,
                    )
                    .await?
                }
            };
            if delivery == FollowerDelivery::ReceiverClosed {
                check()?;
                binding()?;
            }
            Ok(delivery)
        }
        .await;
        if matches!(result, Ok(FollowerDelivery::Complete)) {
            log::info!(
                "连续固定块整对象校验通过 file={} bytes={}",
                self.source.metadata().id,
                LENGTH,
            );
        }
        result.map_err(|error| match error {
            TapeError::Io(ref e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
                ReadError::Failed(error.to_string())
            }
            TapeError::ReadIntegrity(_) => ReadError::Failed(error.to_string()),
            TapeError::LocalCapacity { .. } | TapeError::LocalSpace { .. } => {
                ReadError::Busy(error.to_string())
            }
            _ => ReadError::Lost(error.to_string()),
        })
    }
}

async fn publish_verified_follower(
    output: &RangeOutput,
    mut verified: Bytes,
    publish: impl Fn(&RangeOutput, Bytes) -> Result<()>,
    closing_proof: impl Future<Output = Result<()>>,
) -> Result<FollowerDelivery> {
    // The caller has verified the entire fixed-size object. Share its one
    // HTTP buffer across the two frames and hold back the terminal bytes.
    let terminal = verified.split_off(verified.len() - TERMINAL_BYTES);
    if enqueue_follower_frame(output, verified, &publish)? == FollowerDelivery::ReceiverClosed {
        return Ok(FollowerDelivery::ReceiverClosed);
    }
    publish_follower_terminal(output, terminal, publish, closing_proof).await
}

async fn publish_follower_terminal(
    output: &RangeOutput,
    terminal: Bytes,
    publish: impl Fn(&RangeOutput, Bytes) -> Result<()>,
    closing_proof: impl Future<Output = Result<()>>,
) -> Result<FollowerDelivery> {
    if let Err(error) = output.wait_to_complete() {
        if output.receiver_closed() {
            return Ok(FollowerDelivery::ReceiverClosed);
        }
        return Err(error.into());
    }
    closing_proof.await?;
    enqueue_follower_frame(output, terminal, publish)
}

fn enqueue_follower_frame(
    output: &RangeOutput,
    frame: Bytes,
    publish: impl FnOnce(&RangeOutput, Bytes) -> Result<()>,
) -> Result<FollowerDelivery> {
    match publish(output, frame) {
        Ok(()) => Ok(FollowerDelivery::Complete),
        Err(TapeError::Io(error))
            if error.kind() == std::io::ErrorKind::BrokenPipe && output.receiver_closed() =>
        {
            Ok(FollowerDelivery::ReceiverClosed)
        }
        Err(error) => Err(error),
    }
}

fn read_batches(
    bytes: &mut [u8],
    batch_bytes: usize,
    mut read: impl FnMut(&mut [u8]) -> Result<bool>,
) -> Result<bool> {
    for batch in bytes.chunks_exact_mut(batch_bytes) {
        if !read(batch)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn matches_payload(bytes: &[u8], expected: [u8; 32], checksums: &RangeChecksums) -> bool {
    bytes.len() as u64 == LENGTH
        && <[u8; 32]>::from(Sha256::digest(bytes)) == expected
        && checksums.first_offset == 0
        && bytes
            .chunks(RANGE_CHUNK_BYTES as usize)
            .map(|part| <[u8; 32]>::from(Sha256::digest(part)))
            .eq(checksums.digests.iter().copied())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::media_read::range::{self, RangeFrame};

    #[tokio::test]
    async fn follower_prefix_cannot_complete_without_a_closing_proof() {
        let permit = Arc::new(tokio::sync::Semaphore::new(1))
            .acquire_owned()
            .await
            .unwrap();
        let (output, mut response) = range::pipe(Arc::new(permit), Duration::from_secs(5));
        let bytes = Bytes::from(vec![1; LENGTH as usize]);
        let result = publish_verified_follower(
            &output,
            bytes.clone(),
            |output, frame| Ok(output.try_send_verified(frame)?),
            async {
                let RangeFrame::Data(prefix) = response.try_recv().unwrap() else {
                    panic!("verified prefix must precede the closing proof");
                };
                assert_eq!(prefix, bytes.slice(..LENGTH as usize - TERMINAL_BYTES));
                Err(TapeError::Catalog("测试中的目录结清失败".into()))
            },
        )
        .await;
        assert!(matches!(result, Err(TapeError::Catalog(_))));
        drop(output);
        assert!(
            response.recv().await.is_none(),
            "no terminal frame may escape"
        );
    }

    #[tokio::test]
    async fn follower_releases_the_terminal_bytes_only_after_the_proof() {
        let permit = Arc::new(tokio::sync::Semaphore::new(1))
            .acquire_owned()
            .await
            .unwrap();
        let (output, mut response) = range::pipe(Arc::new(permit), Duration::from_secs(5));
        let mut data = vec![1; LENGTH as usize];
        data[LENGTH as usize - TERMINAL_BYTES..].fill(2);
        let bytes = Bytes::from(data);
        publish_verified_follower(
            &output,
            bytes.clone(),
            |output, frame| Ok(output.try_send_verified(frame)?),
            async {
                let RangeFrame::Data(prefix) = response.try_recv().unwrap() else {
                    panic!("verified prefix expected");
                };
                assert_eq!(prefix, bytes.slice(..LENGTH as usize - TERMINAL_BYTES));
                assert!(response.try_recv().is_err());
                Ok(())
            },
        )
        .await
        .unwrap();
        let RangeFrame::Data(terminal) = response.try_recv().unwrap() else {
            panic!("terminal frame expected");
        };
        assert_eq!(terminal, bytes.slice(LENGTH as usize - TERMINAL_BYTES..));
    }

    #[tokio::test]
    async fn previously_sent_prefix_is_never_repeated_at_closure() {
        for valid in [false, true] {
            let permit = Arc::new(tokio::sync::Semaphore::new(1))
                .acquire_owned()
                .await
                .unwrap();
            let (output, mut response) = range::pipe(Arc::new(permit), Duration::from_secs(5));
            let prefix = Bytes::from(vec![1; LENGTH as usize - TERMINAL_BYTES]);
            let terminal = Bytes::from(vec![2; TERMINAL_BYTES]);
            output.try_send_verified(prefix.clone()).unwrap();
            let result = publish_follower_terminal(
                &output,
                terminal.clone(),
                |output, frame| Ok(output.try_send_verified(frame)?),
                async {
                    assert!(matches!(response.try_recv(), Ok(RangeFrame::Data(bytes)) if bytes == prefix));
                    assert!(response.try_recv().is_err());
                    if valid {
                        Ok(())
                    } else {
                        Err(TapeError::NotReady("测试中的末帧证明失败".into()))
                    }
                },
            )
            .await;
            assert_eq!(result.is_ok(), valid);
            if valid {
                assert!(
                    matches!(response.try_recv(), Ok(RangeFrame::Data(bytes)) if bytes == terminal)
                );
            }
            assert!(response.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn follower_distinguishes_a_closed_receiver_from_a_revoked_output() {
        for receiver_closed in [true, false] {
            let permit = Arc::new(tokio::sync::Semaphore::new(1))
                .acquire_owned()
                .await
                .unwrap();
            let (output, response) = range::pipe(Arc::new(permit), Duration::from_secs(5));
            let mut response = Some(response);
            let cancel = output.cancellation();
            let result = publish_verified_follower(
                &output,
                Bytes::from(vec![1; LENGTH as usize]),
                |output, frame| Ok(output.try_send_verified(frame)?),
                async {
                    assert!(matches!(
                        response.as_mut().unwrap().try_recv(),
                        Ok(RangeFrame::Data(_))
                    ));
                    if receiver_closed {
                        drop(response.take());
                    } else {
                        cancel.send(true).unwrap();
                        assert!(response.as_mut().unwrap().try_recv().is_err());
                    }
                    Ok(())
                },
            )
            .await;
            if receiver_closed {
                assert!(matches!(result, Ok(FollowerDelivery::ReceiverClosed)));
            } else {
                assert!(!output.receiver_closed());
                assert!(matches!(result, Err(TapeError::Io(_))));
            }
        }
    }

    #[test]
    fn follower_checks_every_chunk_and_complete_digest() {
        let mut bytes = vec![1; LENGTH as usize];
        let expected = Sha256::digest(&bytes).into();
        let mut checksums = RangeChecksums {
            first_offset: 0,
            digests: bytes
                .chunks(RANGE_CHUNK_BYTES as usize)
                .map(|part| Sha256::digest(part).into())
                .collect(),
        };
        assert!(matches_payload(&bytes, expected, &checksums));
        checksums.digests[1][0] ^= 1;
        assert!(!matches_payload(&bytes, expected, &checksums));
        checksums.digests[1][0] ^= 1;
        bytes[0] ^= 1;
        assert!(!matches_payload(&bytes, expected, &checksums));
    }
    #[test]
    fn configured_batches_stop_on_short_or_lease_error() {
        let mut bytes = vec![0; LENGTH as usize];
        for batch in [2 << 20, 4 << 20] {
            let mut count = 0;
            assert!(
                read_batches(&mut bytes, batch, |part| {
                    assert_eq!(part.len(), batch);
                    count += 1;
                    Ok(true)
                })
                .unwrap()
            );
            assert_eq!(count, LENGTH as usize / batch);
            let mut count = 0;
            assert!(
                !read_batches(&mut bytes, batch, |_| {
                    count += 1;
                    Ok(false)
                })
                .unwrap()
            );
            assert_eq!(count, 1);
            let mut count = 0;
            assert!(
                read_batches(&mut bytes, batch, |_| {
                    count += 1;
                    Err(TapeError::NotReady("lease expired".into()))
                })
                .is_err()
            );
            assert_eq!(count, 1);
        }
    }
    #[test]
    fn independent_follower_device_failure_blocks_head_restoration() {
        use crate::scsi::device::ScsiResult;

        struct Device(Cell<usize>);
        impl ScsiTransport for Device {
            fn identity(&self) -> &str {
                "fixed-follower-test"
            }
            fn execute_read(&self, _: &[u8], _: &mut [u8], _: u32) -> Result<ScsiResult> {
                self.0.set(self.0.get() + 1);
                Err(TapeError::ReservationConflict {
                    device: self.identity().into(),
                })
            }
            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                self.0.set(self.0.get() + 1);
                panic!("head restoration must not reach device after follower fault")
            }
            fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
                self.0.set(self.0.get() + 1);
                panic!("head MODE SELECT restoration must not reach device")
            }
        }
        let device = Device(Cell::new(0));
        let fault = SharedFault::default();
        let head = Guard::new(&device, || fault.check());
        let follower = Guard::new(&device, || Ok(()));
        let mut buffer = [0; 32];
        assert!(
            fault
                .observe(follower.execute_read(&[0x08], &mut buffer, 100))
                .is_err()
        );
        assert!(head.verify_proof().is_err());
        assert!(head.execute_write(&[0x55], &[0], 100).is_err());
        assert_eq!(device.0.get(), 1);

        let fault = SharedFault::default();
        let first = ReadLease::start(|| Ok(()), || {}).unwrap();
        let second = ReadLease::start(|| Ok(()), || {}).unwrap();
        fault.retain(0, &first);
        let head = Guard::new(&device, || fault.check());
        let follower = Guard::new(&device, || {
            fault.check()?;
            second.check()
        });
        first.revoke();
        assert!(follower.execute_read(&[0x08], &mut buffer, 100).is_err());
        fault.release(0);
        assert!(fault.check().is_err());
        assert!(head.execute_write(&[0x55], &[0], 100).is_err());
        assert_eq!(device.0.get(), 1);
    }
}
