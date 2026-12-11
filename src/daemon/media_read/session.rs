//! One bounded, non-transferable read proof per library execution instance.
//! The client supplies read order; actual extent positioning remains verified.
use super::range::{RangeOutput, RangeRequest, RangeWriter};
use super::*;
use crate::ltfs::mam::{Mam, vcr_is_valid, vcr_matches};
use crate::ltfs::recovery::{CapturedReadIndex, capture_current_read_index};
use crate::managed_catalog::{RANGE_CHUNK_BYTES, RangeChecksumBuilder};
use crate::tape::commands::{BATCH_RECORD_BYTES, BATCH_RECORDS};

const _: () = assert!(RANGE_CHUNK_BYTES as usize == BATCH_RECORD_BYTES * BATCH_RECORDS);
// Four complete checksum chunks were the first size with a consistent
// batching benefit in the B-library HTTP measurements.
const MIN_FIXED_READ_BYTES: u64 = 8 << 20;

pub(crate) struct ReadSession {
    device: String,
    route: ActiveLibraryRoute,
    key: ReservationKey,
    guard: (u64, usize),
    epoch: u64,
    medium_change: Option<[u8; 32]>,
    last_range: Option<RangeRequest>,
    vcr: Vec<u8>,
    label: LtfsLabel,
    head: ActiveLoadedVolumeHead,
    captured: CapturedReadIndex,
}

/// The label read during this request's guarded cold mount.
pub(crate) struct MountedReadLabel {
    label: LtfsLabel,
    device: String,
    epoch: u64,
    guard: (u64, usize),
}

impl MountedReadLabel {
    pub(crate) fn witnessed(label: LtfsLabel, device: &dyn TapeTransport) -> Option<Self> {
        Some(Self {
            label,
            device: device.identity().into(),
            epoch: device.session_epoch()?,
            guard: device.execution_guard()?,
        })
    }

    fn matches(&self, device: &dyn TapeTransport, volume: Uuid) -> bool {
        self.label.volume_uuid == volume
            && self.device == device.identity()
            && Some(self.epoch) == device.session_epoch()
            && Some(self.guard) == device.execution_guard()
    }
}

enum SessionBody {
    File(File),
    Range(bytes::Bytes),
}

struct SessionRead {
    verified_head: ActiveIndexIdentity,
    metadata: ReadMetadata,
    physical: VerifiedPhysicalPlan,
    body: SessionBody,
}

impl ActiveMediaReader<'_> {
    /// Reuse only a live, unchanged physical head. Unsupported transports,
    /// imported aliases and historical/hashless bodies use the original path.
    /// Taking the old proof makes every error discard it rather than renew it.
    pub(crate) async fn read_with_session(
        &self,
        path: &[u8],
        pool: Option<Uuid>,
        cache_dir: &Path,
        spool_dir: &Path,
        session: (&mut Option<ReadSession>, Option<MountedReadLabel>),
    ) -> Result<Option<ActiveMediaRead>> {
        let result = self
            .read_session(
                ReadTarget::Published(path),
                pool,
                cache_dir,
                spool_dir,
                session,
                None,
            )
            .await?;
        match result {
            Some(SessionRead {
                verified_head,
                metadata,
                physical,
                body: SessionBody::File(file),
            }) => Ok(Some(ActiveMediaRead {
                verified_head,
                metadata,
                physical,
                file,
            })),
            None => {
                self.read_with_cache_scoped(path, pool, cache_dir, spool_dir)
                    .await
            }
            _ => unreachable!("whole read returned a range"),
        }
    }

    pub(crate) async fn read_loaded_with_session(
        &self,
        owner: &DriveReadOwner,
        path: &[u8],
        pool: Uuid,
        spool_dir: &Path,
        saved: &mut Option<ReadSession>,
    ) -> Result<Option<ActiveMediaRead>> {
        let target = ReadTarget::LoadedDrive(path, owner);
        match self
            .read_session(
                target,
                Some(pool),
                spool_dir,
                spool_dir,
                (saved, None),
                None,
            )
            .await?
        {
            Some(SessionRead {
                verified_head,
                metadata,
                physical,
                body: SessionBody::File(file),
            }) => Ok(Some(ActiveMediaRead {
                verified_head,
                metadata,
                physical,
                file,
            })),
            None => self.read_loaded_drive(owner, path, pool, spool_dir).await,
            _ => unreachable!("whole read returned a range"),
        }
    }

    pub(crate) async fn read_range_with_session(
        &self,
        path: &[u8],
        pool: Uuid,
        owner: Option<&DriveReadOwner>,
        spool_dir: &Path,
        session: (&mut Option<ReadSession>, Option<MountedReadLabel>),
        range: (RangeRequest, &RangeOutput),
    ) -> Result<Option<(ActiveIndexIdentity, bytes::Bytes)>> {
        let target = match owner {
            Some(owner) => ReadTarget::LoadedDrive(path, owner),
            None => ReadTarget::Published(path),
        };
        let result = self
            .read_session(
                target,
                Some(pool),
                spool_dir,
                spool_dir,
                session,
                Some(range),
            )
            .await?;
        match result {
            Some(SessionRead {
                verified_head,
                body: SessionBody::Range(bytes),
                ..
            }) => Ok(Some((verified_head, bytes))),
            None => Ok(None),
            _ => unreachable!("range read returned a whole file"),
        }
    }

    async fn read_session(
        &self,
        target: ReadTarget<'_>,
        pool: Option<Uuid>,
        cache_dir: &Path,
        spool_dir: &Path,
        (saved, mounted_label): (&mut Option<ReadSession>, Option<MountedReadLabel>),
        range: Option<(RangeRequest, &RangeOutput)>,
    ) -> Result<Option<SessionRead>> {
        let Some(source) = target.resolve(self).await? else {
            return Ok(None);
        };
        require_pool(pool, source.placement().pool_id)?;
        let authority = target.authority(source.copy().volume_id);
        let fence = authority.catalog_fence(self);
        let binding = source.layout_binding();
        let expected = if let Some((request, _)) = range {
            let metadata = source.metadata();
            if metadata.id != request.file || metadata.head.version != request.version {
                return Err(TapeError::ReadIntegrity("范围读取期间对象版本改变"));
            }
            let Some(binding) = binding else {
                return Ok(None);
            };
            let Some(checksums) = self
                .catalog
                .read_range_checksums(binding, request.start, request.end)
                .await
                .map_err(|e| TapeError::Catalog(e.to_string()))?
            else {
                return Ok(None);
            };
            Some(checksums)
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
        // Admission precedes label/index/body reads and no bytes escape this
        // anonymous file before the final data, catalog and device checks.
        let file = if range.is_none() {
            Some(retry_after_space_reclaim(
                || download_file(spool_dir, source.copy().size, self.storage),
                || reclaim_cache_space(cache_dir, self.storage),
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
        // Do not consume a reset UA and then accept an old proof. Cold reads
        // still use the established label/recovery path below.
        let previous = previous.filter(|s| {
            s.device == self.device.identity()
                && s.route == self.route
                && s.key == self.key
                && s.guard == guard
                && Some(s.epoch) == epoch
                && (range.is_none() || s.medium_change == medium_change)
                && s.head == head
        });
        if previous.is_some() {
            self.device
                .execute_no_data(&crate::scsi::cdb::test_unit_ready(), 10_000)?;
        }
        self.check_device_owner()?;
        let previous = previous.filter(|_| self.device.session_epoch() == epoch);
        // The direct query arms IBM's VCR update on the next write. An
        // adjacent range can compare a fresh list value to that same anchor.
        let continuation = previous.as_ref().filter(|session| {
            range.is_some_and(|(next, _)| {
                session.last_range.is_some_and(|last| next.continues(last))
            })
        });
        let mam = Mam::with_partition(self.device, 0);
        let adjacent = continuation.is_some();
        let omit_vcr = adjacent && medium_change.is_some();
        let (vcr, previous, list_vcr) = match continuation {
            Some(session) if omit_vcr => (
                Some(bytes::Bytes::copy_from_slice(&session.vcr)),
                previous,
                false,
            ),
            Some(session) => {
                let fresh = mam.read_vcr_from_attribute_list()?.filter(|v| {
                    self.device.session_epoch() == epoch
                        && vcr_is_valid(v)
                        && vcr_matches(&session.vcr, v)
                });
                if fresh.is_some() {
                    (fresh, previous, true)
                } else {
                    (mam.read_vcr()?, None, false)
                }
            }
            None => {
                // Probe before streaming, then arm the direct VCR anchor.
                // The first range must already close with a list query: its
                // closing command is on the next range's critical path.
                let listed = if medium_change.is_none()
                    && range
                        .is_some_and(|(request, _)| request.end.is_multiple_of(RANGE_CHUNK_BYTES))
                {
                    mam.read_vcr_from_attribute_list()?
                } else {
                    None
                };
                let direct = mam.read_vcr()?;
                let list_vcr = listed
                    .as_ref()
                    .zip(direct.as_ref())
                    .is_some_and(|(list, anchor)| vcr_is_valid(list) && vcr_matches(list, anchor));
                (direct, previous, list_vcr)
            }
        };
        self.check_readable_for(authority).await?;
        let Some(vcr) = vcr.filter(|v| vcr_is_valid(v)) else {
            drop(previous);
            drop(file);

            return Ok(None);
        };
        let reusable =
            previous.filter(|s| self.device.session_epoch() == epoch && vcr_matches(&s.vcr, &vcr));
        if adjacent && (omit_vcr || list_vcr) && reusable.is_none() {
            return Err(TapeError::NotReady("顺序续读准备期间设备代次改变".into()));
        }
        let same_captured_medium = reusable
            .as_ref()
            .is_none_or(|session| session.medium_change == medium_change);
        let mut session = match reusable {
            Some(session) => session,
            None => {
                let label = match mounted_label {
                    Some(mounted) if mounted.matches(self.device, head.volume_id) => mounted.label,
                    _ => read_label_only(self.device)?,
                };
                if label.volume_uuid != head.volume_id {
                    return Err(TapeError::Catalog("顺序读介质卷 UUID 不符".into()));
                }
                let mut budget = RecoveryBudget::default();
                budget.index_scratch.directory = spool_dir.to_path_buf();
                budget.index_scratch.max_bytes = self.storage.index_bytes;
                budget.index_scratch.headroom_bytes = self.storage.headroom_bytes;
                let captured = retry_after_space_reclaim(
                    || capture_current_read_index(&TapeDrive::new(self.device), &label, &budget),
                    || reclaim_cache_space(cache_dir, self.storage),
                )?;
                if ActiveIndexIdentity::from(captured.construct()) != head.index {
                    return Err(TapeError::Catalog(
                        "顺序读实测索引与 FDB 当前卷头不符".into(),
                    ));
                }
                self.catalog
                    .verify_active_index_predecessors_with_fence(
                        self.serial,
                        self.route,
                        fence,
                        head.index,
                        &captured
                            .predecessors()
                            .iter()
                            .copied()
                            .map(ActiveIndexIdentity::from)
                            .collect::<Vec<_>>(),
                    )
                    .await
                    .map_err(|e| TapeError::Catalog(e.to_string()))?;
                self.check_readable_for(authority).await?;
                ReadSession {
                    device: self.device.identity().into(),
                    route: self.route,
                    key: self.key,
                    guard,
                    epoch: 0,
                    medium_change,
                    last_range: None,
                    vcr: vcr.to_vec(),
                    label,
                    head,
                    captured,
                }
            }
        };
        let plan = VerifiedPhysicalPlan::from_current_read(
            &source,
            &session.captured,
            &session.label,
            spool_dir,
            self.storage,
        )?;
        let Some(plan) = plan else {
            // A retained historical UID may no longer occur in the current
            // tree, or may describe a different version. Preserve its exact
            // original construct; never redirect it merely by name or size.
            drop(session);
            drop(file);

            return Ok(None);
        };
        let plan = if let Some(binding) = source.layout_binding() {
            if plan.scratch_bytes().saturating_add(binding.encoded_bytes())
                > self.storage.index_bytes
            {
                // Optional session comparison must not double the plan budget.
                drop(plan);
                drop(session);
                drop(file);

                return Ok(None);
            }
            let temporary = download_file(
                spool_dir,
                binding.encoded_bytes(),
                ReadStorageBudget {
                    download_bytes: self.storage.index_bytes,
                    ..self.storage
                },
            )?;
            let stored = self
                .catalog
                .prepare_body_read_plan(binding, temporary, self.storage.index_bytes)
                .await?;
            if !plan.same_location(&stored)? {
                // The current view cannot substitute a different physical
                // position for this original copy's authoritative FDB layout.
                drop(stored);
                drop(plan);
                drop(session);
                drop(file);

                return Ok(None);
            }
            stored
        } else {
            return Err(TapeError::Catalog("顺序读缺少已发布 FDB 正文布局".into()));
        };
        let tracked =
            crate::daemon::executor::fdb_monitor::Tracked::new(self.device, "sequential_read");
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
        let reservation = crate::scsi::reservation::ReadHolderCheck::default();
        let checked = crate::daemon::executor::fdb_operation_guard::Guard::new(&tracked, || {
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
            reject_error()?;
            futures_executor::block_on(body_reader.check_read_catalog_for(authority))?;
            body_reader.check_device_permission()?;
            reservation.verify(body_reader.device, body_reader.key)?;
            reject_error()
        });
        if range.is_some()
            && medium_change.is_some()
            && self.device.medium_change_token() != medium_change
        {
            return Err(TapeError::NotReady(
                "顺序读开始前共享介质变化证明失效".into(),
            ));
        }
        let mut collector = None;
        let body = match (range, expected, file) {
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
                let drive = TapeDrive::new(&checked);
                let bytes = RangeWriter::stream(request, checksums, end, output, |writer| {
                    drive.read_forward_to(
                        partition,
                        block,
                        &mut writer.buffer()?[..record_size as usize],
                    )?;
                    let full_bytes = (end - start) / RANGE_CHUNK_BYTES * RANGE_CHUNK_BYTES;
                    if record_size == BATCH_RECORD_BYTES as u64
                        && full_bytes >= MIN_FIXED_READ_BYTES
                        && let Some(batch_end) = block.checked_add(full_bytes / record_size)
                        && batch_end <= u64::from(u32::MAX)
                        && let Some(short_at) = drive.with_fixed_batches(|| {
                            writer.read_batches(|buffer| drive.read_fixed_batch(buffer))
                        })?
                    {
                        if let Some(short_at) = short_at {
                            let retry = block + (short_at - start) / record_size;
                            drive.locate(partition, retry, true)?;
                            if !drive.position_matches(partition, retry)? {
                                return Err(TapeError::NotReady("短记录回退后的带位不符".into()));
                            }
                        } else if !drive.position_matches(partition, batch_end)? {
                            return Err(TapeError::NotReady("固定块批读后的带位不符".into()));
                        }
                    }
                    writer.read_records(record_size as usize, |buffer| drive.read_block(buffer))
                })?;
                SessionBody::Range(bytes)
            }
            (None, None, Some(file)) => {
                let mut writer = DigestingFile {
                    file,
                    remaining: source.copy().size,
                    digest: ReadDigest::Sha256(Sha256::new()),
                    range_checksums: RangeChecksumBuilder::new(&plan),
                };
                crate::ltfs::volume::read_extent_plan_sequential_to_writer(
                    &checked,
                    &session.label,
                    plan.path(),
                    plan.length(),
                    plan.extents(),
                    &mut writer,
                )?;
                let ReadDigest::Sha256(hash) = writer.digest else {
                    unreachable!("SHA-only sequential body proof")
                };
                if writer.remaining != 0
                    || ContentDigest::Sha256(hash.finalize().into()) != source.copy().content_digest
                {
                    return Err(TapeError::Catalog("顺序读正文长度或 SHA-256 不符".into()));
                }
                collector = writer.range_checksums;
                writer.file.rewind()?;
                SessionBody::File(writer.file)
            }
            _ => unreachable!("checked read output"),
        };
        checked.verify_proof()?;
        // All expected position changes have ended. The final catalog and
        // reservation checks must preserve the device observations just proved.
        let finished_epoch = self.device.session_epoch();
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
        if !omit_vcr {
            let mam = Mam::with_partition(&checked, 0);
            let after_vcr = if list_vcr {
                mam.read_vcr_from_attribute_list()?
            } else {
                mam.read_vcr()?
            }
            .filter(|v| vcr_is_valid(v) && vcr_matches(v, &vcr))
            .ok_or_else(|| TapeError::Catalog("顺序读期间介质 VCR 改变或不可确认".into()))?;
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
        session.medium_change = medium_change.filter(|_| same_captured_medium && same_medium);
        session.last_range = if session.medium_change.is_some() || list_vcr {
            range.map(|(request, _)| request)
        } else {
            None
        };
        if let (Some(binding), Some(collector)) = (binding, collector)
            && let Err(error) = self
                .catalog
                .record_range_checksums(self.serial, self.route, fence, binding, collector)
                .await
        {
            log::warn!("登记可重建的范围摘要失败: {error}");
        }
        *saved = Some(session);
        Ok(Some(SessionRead {
            metadata: source.metadata(),
            physical: plan,
            verified_head: head.index,
            body,
        }))
    }
}
