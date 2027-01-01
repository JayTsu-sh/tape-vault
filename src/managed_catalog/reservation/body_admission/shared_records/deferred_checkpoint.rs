//! Isolated original shared group forced DP/IP checkpoint. The same sealed
//! physical construct is recovered after an unknown index or VCI response.
use super::deferred_publish::{Group, source_key};
use super::*;
use crate::ltfs::volume::{
    CommittedIndexConstruct, DeferredCheckpointDescription, DeferredIncrementalProof,
};
use crate::ltfs::volume::{SharedBodyEnd, VerifiedDeferredCheckpoint};
use crate::scsi::reservation::ReservationKey;

/// One independently retained physical witness spans the cold mount, original
/// issue, all DP/IP mutations, MAM and final media verification.
pub(crate) struct SharedCheckpointTransport<'a> {
    device: &'a dyn crate::scsi::transport::ScsiTransport,
    _lane: crate::scsi::transport::GuardedLaneScope<'a>,
    execution: (u64, usize),
    handle: uuid::Uuid,
    medium: std::cell::Cell<Option<[u8; 32]>>,
    session: std::cell::Cell<u64>,
    mutations_allowed: std::cell::Cell<bool>,
    recovery_barrier_allowed: std::cell::Cell<bool>,
    recovery_record_allowed: std::cell::Cell<Option<(usize, [u8; 32])>>,
    mutation_seen: std::cell::Cell<bool>,
    failed: std::cell::Cell<bool>,
}

impl<'a> SharedCheckpointTransport<'a> {
    pub(in crate::managed_catalog) fn new(
        device: &'a dyn crate::scsi::transport::ScsiTransport,
    ) -> TapeResult<Self> {
        let execution = device.execution_guard().ok_or_else(Self::lost)?;
        let (handle, lane) = crate::scsi::transport::pin_recovery_lane(device)?;
        let medium = crate::scsi::transport::shared_medium_evidence(device)?;
        let session = device.session_epoch().ok_or_else(Self::lost)?;
        let transport = Self {
            device,
            _lane: lane,
            execution,
            handle,
            medium: std::cell::Cell::new(medium),
            session: std::cell::Cell::new(session),
            mutations_allowed: std::cell::Cell::new(false),
            recovery_barrier_allowed: std::cell::Cell::new(false),
            recovery_record_allowed: std::cell::Cell::new(None),
            mutation_seen: std::cell::Cell::new(false),
            failed: std::cell::Cell::new(false),
        };
        transport.check()?;
        Ok(transport)
    }

    fn lost() -> TapeError {
        TapeError::ReadIntegrity("共享检查点原物理命令连续性改变")
    }

    pub(in crate::managed_catalog) fn check(&self) -> TapeResult<()> {
        if self.failed.get()
            || self.device.execution_guard() != Some(self.execution)
            || self.device.guarded_handle_id() != Some(self.handle)
            || crate::scsi::transport::shared_medium_evidence(self.device).ok()
                != Some(self.medium.get())
            || self.device.session_epoch() != Some(self.session.get())
        {
            self.failed.set(true);
            return Err(Self::lost());
        }
        Ok(())
    }

    /// Only the same strictly tracked, unmodified dispatcher may refresh a
    /// mounted observation after original-body reads moved its tape head.
    pub(crate) fn require_unmodified_mount(
        &self,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> TapeResult<()> {
        if self.mutation_seen.get()
            || self.recovery_barrier_allowed.get()
            || self.recovery_record_allowed.get().is_some()
        {
            return Err(Self::lost());
        }
        self.check_retained_mount_lane(device)
    }

    pub(crate) fn check_retained_mount_lane(
        &self,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> TapeResult<()> {
        if !std::ptr::addr_eq(device, self as &dyn crate::scsi::transport::ScsiTransport) {
            return Err(Self::lost());
        }
        self.check()
    }

    /// Reestablish original successful body durability after exact cold
    /// verification. No new index command is authorized by this permission.
    pub(in crate::managed_catalog) fn permit_recovery_body_barrier(&self) -> TapeResult<()> {
        self.check()?;
        if self.mutations_allowed.get()
            || self.recovery_record_allowed.get().is_some()
            || self.recovery_barrier_allowed.replace(true)
        {
            self.failed.set(true);
            return Err(Self::lost());
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn permit_recovery_record(&self, size: usize, sha: [u8; 32]) -> TapeResult<()> {
        self.check()?;
        if self.mutations_allowed.get()
            || self.recovery_barrier_allowed.get()
            || self
                .recovery_record_allowed
                .replace(Some((size, sha)))
                .is_some()
        {
            self.failed.set(true);
            return Err(Self::lost());
        }
        Ok(())
    }

    pub(in crate::managed_catalog) fn permit_mutations(&self) -> TapeResult<()> {
        self.check()?;
        self.mutations_allowed.set(true);
        Ok(())
    }

    fn invoke(
        &self,
        cdb: &[u8],
        requested_bytes: usize,
        command: impl FnOnce() -> TapeResult<crate::scsi::device::ScsiResult>,
    ) -> TapeResult<crate::scsi::device::ScsiResult> {
        use crate::scsi::cdb::opcode::*;
        self.check()?;
        let op = *cdb.first().ok_or_else(Self::lost)?;
        let mutation = matches!(op, WRITE_6 | WRITE_FILEMARKS_6 | WRITE_ATTRIBUTE);
        let original_barrier = mutation
            && !self.mutations_allowed.get()
            && cdb == crate::scsi::cdb::write_filemarks(0)
            && self.recovery_barrier_allowed.replace(false);
        let original_record = op == WRITE_6
            && !self.mutations_allowed.get()
            && self
                .recovery_record_allowed
                .get()
                .is_some_and(|(size, _)| cdb == crate::scsi::cdb::write_6(false, size as u32));
        if (mutation && !self.mutations_allowed.get() && !original_barrier && !original_record)
            || (!mutation
                && !matches!(
                    op,
                    TEST_UNIT_READY
                        | INQUIRY
                        | MODE_SENSE_6
                        | MODE_SENSE_10
                        | LOG_SENSE
                        | PERSISTENT_RESERVE_IN
                        | READ_6
                        | REWIND
                        | SPACE_6
                        | READ_POSITION
                        | REPORT_DENSITY_SUPPORT
                        | LOCATE_16
                        | READ_ATTRIBUTE
                ))
        {
            self.failed.set(true);
            return Err(Self::lost());
        }
        if mutation {
            self.mutation_seen.set(true);
        }
        let result = match command() {
            Ok(result) => result,
            Err(error @ TapeError::ScsiCommand { .. })
                if error.sense_info().is_some_and(|sense| {
                    (matches!(op, READ_6 | SPACE_6) && sense.current_condition() == Some((8, 0, 5)))
                        || (cdb == crate::scsi::cdb::mode_sense_10_subpage(0x10, 1, 128)
                            && sense.current_condition() == Some((5, 0x24, 0))
                            && !sense.filemark
                            && !sense.ili
                            && !sense.eom)
                }) =>
            {
                self.session
                    .set(self.session.get().checked_add(1).ok_or_else(Self::lost)?);
                self.check()?;
                return Err(error);
            }
            Err(error) => {
                self.failed.set(true);
                return Err(error);
            }
        };
        let known_boundary = matches!(op, READ_6 | SPACE_6)
            && result.status == 2
            && (result.sense.is_ok() && (result.sense.filemark || result.sense.ili)
                || (op == SPACE_6 && result.sense.current_condition() == Some((0, 0, 4))));
        if result.status == 0 {
            let expected = if mutation {
                requested_bytes
            } else {
                result.transferred
            };
            crate::tape::commands::require_strict_deferred_response(&result, expected)
                .inspect_err(|_| self.failed.set(true))?;
        } else if !known_boundary || !result.valid_transfer_count() {
            self.failed.set(true);
            return Err(Self::lost());
        }
        if mutation {
            let session = self.device.session_epoch().ok_or_else(Self::lost)?;
            let medium = crate::scsi::transport::shared_medium_transition(
                self.device,
                op,
                self.medium.get(),
                self.session.get(),
                session,
            )
            .inspect_err(|_| self.failed.set(true))?;
            self.medium.set(medium);
            self.session.set(session);
        } else if crate::scsi::transport::changes_session(cdb) || result.status != 0 {
            self.session
                .set(self.session.get().checked_add(1).ok_or_else(Self::lost)?);
        }
        self.check()?;
        Ok(result)
    }
}

#[allow(dead_code)]
impl crate::scsi::transport::ScsiTransport for SharedCheckpointTransport<'_> {
    crate::scsi::transport::forward_fc_path!(device);
    #[cfg(feature = "fdb")]
    fn guarded_holder_snapshot(
        &self,
        request: crate::scsi::reservation::HolderSnapshot<'_>,
    ) -> Option<TapeResult<()>> {
        request.through(self.device, &|cdb, len, read| self.invoke(cdb, len, read))
    }

    fn execute_no_data(
        &self,
        cdb: &[u8],
        timeout: u32,
    ) -> TapeResult<crate::scsi::device::ScsiResult> {
        if self.recovery_record_allowed.get().is_some()
            && cdb.first() == Some(&crate::scsi::cdb::opcode::WRITE_6)
        {
            self.failed.set(true);
            return Err(Self::lost());
        }
        self.invoke(cdb, 0, || self.device.execute_no_data(cdb, timeout))
    }
    fn execute_read(
        &self,
        cdb: &[u8],
        bytes: &mut [u8],
        timeout: u32,
    ) -> TapeResult<crate::scsi::device::ScsiResult> {
        if self.recovery_record_allowed.get().is_some()
            && cdb.first() == Some(&crate::scsi::cdb::opcode::WRITE_6)
        {
            self.failed.set(true);
            return Err(Self::lost());
        }
        self.invoke(cdb, bytes.len(), || {
            self.device.execute_read(cdb, bytes, timeout)
        })
    }
    fn execute_write(
        &self,
        cdb: &[u8],
        bytes: &[u8],
        timeout: u32,
    ) -> TapeResult<crate::scsi::device::ScsiResult> {
        let allowed = self.recovery_record_allowed.get();
        if let Some((size, sha)) = allowed {
            if bytes.len() != size
                || <[u8; 32]>::from(Sha256::digest(bytes)) != sha
                || cdb != crate::scsi::cdb::write_6(false, size as u32)
            {
                self.failed.set(true);
                return Err(Self::lost());
            }
        }
        let result = self.invoke(cdb, bytes.len(), || {
            self.device.execute_write(cdb, bytes, timeout)
        });
        self.recovery_record_allowed.set(None);
        result
    }
    fn identity(&self) -> &str {
        self.device.identity()
    }
    fn session_epoch(&self) -> Option<u64> {
        self.device.session_epoch()
    }
    fn medium_change_token(&self) -> Option<[u8; 32]> {
        self.device.medium_change_token()
    }
    fn execution_guard(&self) -> Option<(u64, usize)> {
        self.device.execution_guard()
    }
    fn supports_single_medium_mutation(&self) -> bool {
        self.device.supports_single_medium_mutation()
    }
    fn verify_single_medium_mutation(
        &self,
        opcode: u8,
        previous: [u8; 32],
        previous_session: u64,
        current: [u8; 32],
        current_session: u64,
    ) -> bool {
        self.device.verify_single_medium_mutation(
            opcode,
            previous,
            previous_session,
            current,
            current_session,
        )
    }
}

fn corrupt() -> CatalogError {
    CatalogError::Corrupt("延迟共享索引原检查点证据不同")
}
fn tape(error: CatalogError) -> TapeError {
    TapeError::Catalog(error.to_string())
}
fn committed(index: ActiveIndexIdentity) -> CommittedIndexConstruct {
    CommittedIndexConstruct {
        volume_uuid: index.volume_uuid,
        generation: index.generation,
        location: index.location,
        sha256: index.sha256,
        incremental: index.incremental,
    }
}
fn proof_hash(group: &Group) -> [u8; 32] {
    Sha256::digest(group.proof.encode()).into()
}

fn encode(group: &Group, plan: &DeferredCheckpointDescription) -> Result<Vec<u8>> {
    let original = group.pending.plan();
    if plan.source_proof != proof_hash(group)
        || plan.after_view != group.after_view
        || ActiveIndexIdentity::from(plan.base) != original.index()
        || plan.dp.volume_uuid != original.index().volume_uuid
        || plan.dp.incremental
        || plan.updates_ip() == plan.incremental_proof.is_some()
        || plan.dp.sha256 == [0; 32]
        || plan.body_end != original.end_block()
        || plan.dp.location.partition != original.index().location.partition
        || original.end_block().checked_add(1) != Some(plan.dp.location.start_block)
        || original.index().generation.checked_add(1) != Some(plan.dp.generation)
        || plan.update_time.len() != 30
        || chrono::DateTime::parse_from_rfc3339(&plan.update_time).is_err()
    {
        return Err(corrupt());
    }
    let (magic, domain) = if plan.updates_ip() {
        (b"SCP1", b"tape-rs/deferred-shared-checkpoint/1")
    } else {
        (b"SCP2", b"tape-rs/deferred-shared-checkpoint/2")
    };
    let mut raw = magic.to_vec();
    raw.extend_from_slice(&plan.source_proof);
    active_volume::encode_index(&mut raw, plan.base.into());
    active_volume::encode_index(&mut raw, plan.dp.into());
    raw.extend_from_slice(&plan.ip_sha256);
    raw.extend_from_slice(&plan.body_end.to_be_bytes());
    raw.extend_from_slice(plan.update_time.as_bytes());
    raw.extend_from_slice(&plan.after_view);
    if let Some(proof) = &plan.incremental_proof {
        let ip = proof.retained_ip;
        if ip.volume_uuid != plan.dp.volume_uuid
            || ip.incremental
            || ip.generation == 0
            || ip.generation > plan.base.generation
            || ip.location.partition == plan.dp.location.partition
            || !matches!(ip.location.partition, 'a' | 'b')
            || ip.location.start_block == 0
            || ip.sha256 == [0; 32]
            || proof.materialized_sha256 == [0; 32]
            || proof.ip_update_time.len() != 30
            || chrono::DateTime::parse_from_rfc3339(&proof.ip_update_time).is_err()
        {
            return Err(corrupt());
        }
        active_volume::encode_index(&mut raw, ip.into());
        raw.extend_from_slice(&proof.materialized_sha256);
        raw.extend_from_slice(proof.ip_update_time.as_bytes());
    }
    let sha = Sha256::new()
        .chain_update(domain)
        .chain_update(group.pending.fingerprint())
        .chain_update(&raw)
        .finalize();
    raw.extend_from_slice(&sha);
    Ok(raw)
}

fn decode(group: &Group, raw: &[u8]) -> Result<DeferredCheckpointDescription> {
    let dp_only = raw.len() == 382 && raw.starts_with(b"SCP2");
    if !dp_only && !(raw.len() == 270 && raw.starts_with(b"SCP1")) {
        return Err(corrupt());
    }
    let volume = group.pending.plan().index().volume_uuid;
    let plan = DeferredCheckpointDescription {
        source_proof: raw[4..36].try_into().expect("length checked"),
        base: committed(active_volume::decode_index(volume, &raw[36..86])?),
        dp: committed(active_volume::decode_index(volume, &raw[86..136])?),
        ip_sha256: raw[136..168].try_into().expect("length checked"),
        body_end: read_u64(&raw[168..176]),
        update_time: std::str::from_utf8(&raw[176..206])
            .map_err(|_| corrupt())?
            .into(),
        after_view: raw[206..238].try_into().expect("length checked"),
        incremental_proof: if dp_only {
            Some(DeferredIncrementalProof {
                retained_ip: committed(active_volume::decode_index(volume, &raw[238..288])?),
                materialized_sha256: raw[288..320].try_into().expect("length checked"),
                ip_update_time: std::str::from_utf8(&raw[320..350])
                    .map_err(|_| corrupt())?
                    .into(),
            })
        } else {
            None
        },
    };
    if encode(group, &plan)? != raw {
        return Err(corrupt());
    }
    Ok(plan)
}

fn history(
    group: &Group,
    description: &DeferredCheckpointDescription,
    plan_raw: &[u8],
    file_count: u64,
) -> active_volume::DeferredCheckpointHistory {
    let first = group.pending.plan().members()[0].intent();
    active_volume::DeferredCheckpointHistory {
        operation: first.operation_id,
        namespace: first.namespace,
        request_epoch: first.request_epoch,
        scan: first.volume_scan_id,
        source_proof: description.source_proof,
        plan_sha: Sha256::digest(plan_raw).into(),
        ip_sha: description.ip_sha256,
        index: description.dp.into(),
        file_count,
    }
}

fn issue_value(raw: &[u8], epoch: u64, reservation: ReservationKey, guard: [u8; 32]) -> Vec<u8> {
    let mut value = b"SCI2".to_vec();
    value.extend_from_slice(&Sha256::digest(raw));
    value.extend_from_slice(&epoch.to_be_bytes());
    value.extend_from_slice(&reservation.0.to_be_bytes());
    value.extend_from_slice(&guard);
    let digest = Sha256::new()
        .chain_update(b"tape-rs/deferred-shared-checkpoint-issue/2")
        .chain_update(&value)
        .finalize();
    value.extend_from_slice(&digest);
    value
}

fn require_issue(raw: &[u8], value: &[u8]) -> Result<()> {
    if value.len() != 116 || !value.starts_with(b"SCI2") {
        return Err(corrupt());
    }
    let epoch = read_u64(&value[36..44]);
    let reservation = ReservationKey(read_u64(&value[44..52]));
    let guard = value[52..84].try_into().expect("length checked");
    if epoch == 0
        || reservation.0 == 0
        || guard == [0; 32]
        || issue_value(raw, epoch, reservation, guard) != value
    {
        return Err(corrupt());
    }
    Ok(())
}

async fn require_issue_at(
    tr: &Transaction,
    original: &DeferredSharedReservation,
    raw: &[u8],
) -> Result<()> {
    let value = tr
        .get(&original.phase_key(b"checkpoint-issued/"), false)
        .await?
        .ok_or_else(corrupt)?;
    require_issue(raw, &value)
}

fn settled_value(
    original: &DeferredSharedReservation,
    raw: &[u8],
    eod: u64,
    files: u64,
) -> Vec<u8> {
    let mut value = b"SCS2".to_vec();
    value.extend_from_slice(&Sha256::digest(raw));
    value.extend_from_slice(&eod.to_be_bytes());
    value.extend_from_slice(&files.to_be_bytes());
    let seal = Sha256::new()
        .chain_update(b"tape-rs/deferred-shared-checkpoint-settlement/2")
        .chain_update(original.phase_key(b"settled/"))
        .chain_update(original.fingerprint())
        .chain_update(&value)
        .finalize();
    value.extend_from_slice(&seal);
    value
}

pub(super) async fn require_settled_at(tr: &Transaction, group: &Group) -> Result<u64> {
    let raw = tr
        .get(&group.pending.phase_key(b"checkpoint/"), false)
        .await?
        .ok_or_else(corrupt)?;
    let plan = decode(group, &raw)?;
    let settled = tr
        .get(&group.pending.phase_key(b"settled/"), false)
        .await?
        .ok_or_else(corrupt)?;
    if settled.len() != 84 || !settled.starts_with(b"SCS2") {
        return Err(corrupt());
    }
    let eod = read_u64(&settled[36..44]);
    let files = read_u64(&settled[44..52]);
    require_issue_at(tr, &group.pending, &raw).await?;
    if eod <= plan.dp.location.start_block
        || settled.as_ref() != settled_value(&group.pending, &raw, eod, files)
        || active_volume::deferred_checkpoint_history_at(tr, plan.dp.into()).await?
            != Some(history(group, &plan, &raw, files))
        || active_volume::stored_file_count_at(tr, plan.dp.into()).await? != Some(files)
    {
        return Err(corrupt());
    }
    Ok(eod)
}

pub(in crate::managed_catalog) async fn shared_history_description_at(
    tr: &Transaction,
    saved: &active_volume::DeferredCheckpointHistory,
) -> Result<Option<DeferredCheckpointDescription>> {
    let Some(raw) = tr
        .get(
            &source_key(
                saved.namespace,
                saved.index.volume_uuid,
                saved.request_epoch,
                saved.operation,
            ),
            false,
        )
        .await?
    else {
        return Ok(None);
    };
    if raw.len() != 52 || !raw.starts_with(b"SDS1") {
        return Err(corrupt());
    }
    let group = Group::load_at(
        tr,
        saved.namespace,
        saved.index.volume_uuid,
        uuid_from(&raw[4..20])?,
    )
    .await?;
    if !group.settled {
        return Err(corrupt());
    }
    group.require_published(tr).await?;
    let plan = tr
        .get(&group.pending.phase_key(b"checkpoint/"), false)
        .await?
        .ok_or_else(corrupt)?;
    let description = decode(&group, &plan)?;
    if history(&group, &description, &plan, saved.file_count) != *saved {
        return Err(corrupt());
    }
    Ok(Some(description))
}

async fn require_authority(
    tr: &Transaction,
    group: &Group,
    route: ActiveLibraryRoute,
    epoch: u64,
    key: ReservationKey,
    ip_catchup: bool,
) -> Result<()> {
    let first = group.pending.plan().members()[0].intent();
    let namespace = volume_write_binding::require_deferred_checkpoint_writer_at(
        tr,
        &first.library_serial,
        route,
        epoch,
        first.volume_id,
        key,
    )
    .await?;
    volume_write_binding::require_execution_at(tr, namespace, first.volume_id, epoch).await?;
    require_no_live_frontier_at(tr, namespace, first.volume_id).await?;
    let (scan, current) =
        active_volume::observed_at(tr, &first.library_serial, first.volume_id).await?;
    let recovering = if ip_catchup && group.settled {
        // This phase owns the original sealed same-generation IP plan.
        // Ordinary tail recovery remains an independent exclusion.
        active_volume::ordinary_recovery_active(tr, first.volume_id).await?
    } else {
        active_volume::recovery_active(tr, first.volume_id).await?
    };
    if namespace != first.namespace
        || route != group.pending.plan().route
        || scan.id != first.volume_scan_id
        || recovering
    {
        return Err(corrupt());
    }
    if !group.settled && current != group.pending.plan().index() {
        return Err(corrupt());
    }
    group.require_published(tr).await
}

impl ManagedCatalog {
    async fn settle_shared_checkpoint(
        &self,
        original: &DeferredSharedReservation,
        route: ActiveLibraryRoute,
        epoch: u64,
        verified: &VerifiedDeferredCheckpoint,
        device: &SharedCheckpointTransport<'_>,
        witness: &SharedBodyEnd,
    ) -> Result<crate::managed_catalog::SettledDeferredCheckpoint> {
        let first = original.plan().members()[0].intent();
        let tr = self.db.create_trx()?;
        let group = Group::load_at(
            &tr,
            first.namespace,
            first.volume_id,
            original.plan().group(),
        )
        .await?;
        require_authority(&tr, &group, route, epoch, verified.reservation(), false).await?;
        let raw = tr
            .get(&original.phase_key(b"checkpoint/"), false)
            .await?
            .ok_or_else(corrupt)?;
        let description = decode(&group, &raw)?;
        require_issue_at(&tr, original, &raw).await?;
        if group.pending.fingerprint() != original.fingerprint()
            || description != *verified.description()
        {
            return Err(corrupt());
        }
        let value = settled_value(original, &raw, verified.dp_eod(), verified.file_count());
        if group.settled {
            if tr
                .get(&original.phase_key(b"settled/"), false)
                .await?
                .as_deref()
                != Some(value.as_slice())
            {
                return Err(corrupt());
            }
        } else {
            active_volume::record_deferred_checkpoint_at(
                &tr,
                &first.library_serial,
                description.base.into(),
                &history(&group, &description, &raw, verified.file_count()),
                group.members.len() as u64,
            )
            .await?;
            for member in &group.members {
                let (_, permit) = matching_at(&tr, &member.source.receipt)
                    .await?
                    .ok_or_else(corrupt)?;
                maintenance::release(&tr, member.intent.namespace, permit)
                    .await?
                    .apply(&tr);
                super::super::super::clear(&tr, &member.intent);
            }
            tr.set(
                &original.phase_key(b"settled-original/"),
                &original.encode(),
            );
            tr.set(&original.phase_key(b"settled/"), &value);
            tr.clear(&original.0.key());
        }
        volume_write_binding::record_deferred_append_tail_at(
            &tr,
            first.namespace,
            epoch,
            description.dp.into(),
            verified.dp_eod(),
        )
        .await?;
        device.check().map_err(|_| corrupt())?;
        witness.check(device).map_err(|_| corrupt())?;
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(
            crate::managed_catalog::SettledDeferredCheckpoint::from_shared_settlement(
                description,
                verified.reservation(),
            ),
        )
    }

    #[cfg(test)]
    pub(crate) async fn checkpoint_deferred_shared_group(
        &self,
        packed: &PackedSharedRecords,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> TapeResult<ActiveIndexIdentity> {
        self.fixture_checkpoint_deferred_shared_after_issue(
            packed,
            route,
            epoch,
            reservation,
            device,
            || {},
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn checkpoint_deferred_shared_dp_only(
        &self,
        packed: &PackedSharedRecords,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> TapeResult<ActiveIndexIdentity> {
        self.checkpoint_deferred_shared(
            DeferredSharedReservation::new(packed).map_err(tape)?,
            route,
            epoch,
            reservation,
            device,
            false,
            || {},
            || true,
        )
        .await?
        .ok_or_else(|| tape(CatalogError::Incomplete))
    }

    #[cfg(test)]
    pub(crate) async fn fixture_checkpoint_deferred_shared_after_issue(
        &self,
        packed: &PackedSharedRecords,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        after_issue: impl FnOnce(),
    ) -> TapeResult<ActiveIndexIdentity> {
        self.checkpoint_deferred_shared(
            DeferredSharedReservation::new(packed).map_err(tape)?,
            route,
            epoch,
            reservation,
            device,
            true,
            after_issue,
            || true,
        )
        .await?
        .ok_or_else(|| tape(CatalogError::Incomplete))
    }

    /// Authenticated original source needs no retained client data.
    pub(crate) async fn checkpoint_original_standalone_shared_group(
        &self,
        namespace: Uuid,
        volume: Uuid,
        group: Uuid,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        force_ip: bool,
        mut admit: impl FnMut() -> bool,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(tape)?;
        let loaded = Group::load_at(&tr, namespace, volume, group)
            .await
            .map_err(tape)?;
        loaded.require_published(&tr).await.map_err(tape)?;
        // Prior DP-only issue is immutable; settle it before same-gen forced IP.
        let prior_raw = tr
            .get(&loaded.pending.phase_key(b"checkpoint/"), false)
            .await
            .map_err(CatalogError::from)
            .map_err(tape)?;
        let dp_only = prior_raw
            .as_ref()
            .map(|raw| decode(&loaded, raw))
            .transpose()
            .map_err(tape)?
            .is_some_and(|p| !p.updates_ip());
        let original = loaded.pending;
        drop(tr);
        let result = self
            .checkpoint_deferred_shared(
                original,
                route,
                epoch,
                reservation,
                device,
                force_ip && !dp_only,
                || {},
                &mut admit,
            )
            .await?;
        if force_ip && dp_only && result.is_some() {
            // A previously issued DP-only plan may now be physically complete.
            // Independently authorized same-generation IP maintenance settles it.
            self.checkpoint_original_standalone_shared_ip_debt(
                namespace,
                volume,
                route,
                epoch,
                reservation,
                device,
                &mut admit,
            )
            .await?;
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            if active_volume::deferred_ip_debt_at(&tr, volume)
                .await
                .map_err(tape)?
                .is_some()
            {
                return Ok(None);
            }
        }
        Ok(result)
    }

    async fn checkpoint_deferred_shared(
        &self,
        original: DeferredSharedReservation,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        force_ip: bool,
        after_issue: impl FnOnce(),
        mut admit: impl FnMut() -> bool,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        let first = original.plan().members()[0].intent();
        let (group, plan, settled_eod, catchup) = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let group = Group::load_at(
                &tr,
                first.namespace,
                first.volume_id,
                original.plan().group(),
            )
            .await
            .map_err(tape)?;
            if group.pending.fingerprint() != original.fingerprint() {
                return Err(tape(corrupt()));
            }
            require_authority(&tr, &group, route, epoch, reservation, false)
                .await
                .map_err(tape)?;
            let raw = tr
                .get(&original.phase_key(b"checkpoint/"), false)
                .await
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let plan = raw
                .as_ref()
                .map(|raw| decode(&group, raw))
                .transpose()
                .map_err(tape)?;
            if let Some(raw) = raw {
                require_issue_at(&tr, &original, &raw).await.map_err(tape)?;
            }
            let settled_eod = if group.settled {
                Some(require_settled_at(&tr, &group).await.map_err(tape)?)
            } else {
                None
            };
            let catchup = if group.settled
                && plan.as_ref().is_some_and(|plan| !plan.updates_ip())
                && active_volume::deferred_ip_debt_at(&tr, first.volume_id)
                    .await
                    .map_err(tape)?
                    .is_none()
            {
                Some(
                    super::super::durable::shared_ip_catchup_description_at(
                        &tr,
                        plan.as_ref().expect("checked plan").dp.into(),
                    )
                    .await
                    .map_err(tape)?,
                )
            } else {
                None
            };
            if force_ip && plan.as_ref().is_some_and(|plan| !plan.updates_ip()) && catchup.is_none()
            {
                return Err(TapeError::RecoveryRestricted {
                    reason: "共享原 DP Full 计划仍需单独 IP 追平".into(),
                });
            }
            (group, plan, settled_eod, catchup)
        };
        if plan.is_none() && !admit() {
            return Ok(None);
        }
        let transport = SharedCheckpointTransport::new(device)?;
        let mut volume = LtfsVolume::mount_for_deferred_recovery(&transport, reservation)?;
        transport.check()?;
        let current = volume.verified_deferred_recovery_index_construct()?;
        let receipt = if let Some(plan) = plan {
            if current != plan.dp {
                return Err(TapeError::RecoveryRestricted {
                    reason: "共享索引原发令结果未明，保留原计划".into(),
                });
            }
            let witness = volume.verify_shared_checkpoint_body(
                original.plan(),
                original.proof(),
                volume.recovery().dp.eod,
            )?;
            if let Some(eod) = settled_eod {
                volume.verify_shared_checkpoint_vci(
                    catchup.as_ref().unwrap_or(&plan),
                    eod,
                    &witness,
                )?;
                transport.check()?;
                return Ok(Some(plan.dp.into()));
            }
            {
                let tr = self
                    .db
                    .create_trx()
                    .map_err(CatalogError::from)
                    .map_err(tape)?;
                let fresh = Group::load_at(
                    &tr,
                    first.namespace,
                    first.volume_id,
                    original.plan().group(),
                )
                .await
                .map_err(tape)?;
                require_authority(&tr, &fresh, route, epoch, reservation, false)
                    .await
                    .map_err(tape)?;
                let raw = tr
                    .get(&original.phase_key(b"checkpoint/"), false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(tape)?
                    .ok_or_else(|| tape(corrupt()))?;
                require_issue_at(&tr, &original, &raw).await.map_err(tape)?;
                if fresh.settled
                    || fresh.pending.fingerprint() != original.fingerprint()
                    || fresh.proof != group.proof
                    || decode(&fresh, &raw).map_err(tape)? != plan
                {
                    return Err(tape(corrupt()));
                }
                witness.check(&transport)?;
            }
            transport.permit_mutations()?;
            volume.recover_verified_shared_checkpoint(
                &crate::managed_catalog::RecordedDeferredCheckpoint::from_shared_issue(
                    plan,
                    reservation,
                ),
                &witness,
            )?
        } else {
            if group.settled || ActiveIndexIdentity::from(current) != original.plan().index() {
                return Err(tape(corrupt()));
            }
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let debt = deferred_debt::Debt::load_at(&tr, &original, &group.proof)
                .await
                .map_err(tape)?;
            let working = debt.replay(&original, volume.index()).map_err(tape)?;
            drop(tr);
            volume.restore_verified_shared_checkpoint(
                original.plan(),
                original.proof(),
                working,
                proof_hash(&group),
                group.after_view,
            )?;
            let prepared = volume.prepare_deferred_checkpoint(
                crate::ltfs::label::ltfs_time_now(),
                false,
                force_ip,
            )?;
            let guard = volume.shared_checkpoint_issue_guard(&prepared)?;
            let raw = encode(&group, prepared.description()).map_err(tape)?;
            let issue = issue_value(&raw, epoch, reservation, guard.fingerprint());
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let fresh = Group::load_at(
                &tr,
                first.namespace,
                first.volume_id,
                original.plan().group(),
            )
            .await
            .map_err(tape)?;
            require_authority(&tr, &fresh, route, epoch, reservation, false)
                .await
                .map_err(tape)?;
            if fresh.settled
                || fresh.pending.fingerprint() != original.fingerprint()
                || encode(&fresh, prepared.description()).map_err(tape)? != raw
                || tr
                    .get(&original.phase_key(b"checkpoint/"), false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(tape)?
                    .is_some()
                || tr
                    .get(&original.phase_key(b"checkpoint-issued/"), false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(tape)?
                    .is_some()
            {
                return Err(tape(corrupt()));
            }
            active_volume::require_checkpoint_target_unoccupied_at(&tr, original.plan().index())
                .await
                .map_err(tape)?;
            if !self
                .checkpoint_turn_at(
                    &tr,
                    &first.library_serial,
                    route,
                    first.volume_id,
                    epoch,
                    !force_ip,
                )
                .await
                .map_err(tape)?
                || !admit()
            {
                return Ok(None);
            }
            guard.check()?;
            tr.set(&original.phase_key(b"checkpoint/"), &raw);
            tr.set(&original.phase_key(b"checkpoint-issued/"), &issue);
            if !Self::commit_checkpoint_seal(tr).await.map_err(tape)? {
                return Ok(None);
            }
            after_issue();
            guard.check()?;
            transport.permit_mutations()?;
            volume.commit_sealed_deferred_checkpoint(
                &crate::managed_catalog::SealedDeferredCheckpoint::from_shared_issue(prepared),
            )?
        };
        transport.check()?;
        let witness = volume.shared_verified_checkpoint_witness(&receipt)?;
        volume.verify_shared_checkpoint_vci(receipt.description(), receipt.dp_eod(), &witness)?;
        transport.check()?;
        let settled = self
            .settle_shared_checkpoint(&original, route, epoch, &receipt, &transport, &witness)
            .await
            .map_err(tape)?;
        volume.finish_deferred_checkpoint(&settled)?;
        Ok(Some(settled.description().dp.into()))
    }
    /// Forced same-generation IP catchup uses permanent original source
    /// evidence, not a reconstructed group or client payload.
    pub(crate) async fn checkpoint_original_standalone_shared_ip_debt(
        &self,
        namespace: Uuid,
        volume: Uuid,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        admit: &mut dyn FnMut() -> bool,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        if !admit() {
            return Ok(None);
        }
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(tape)?;
        let Some(base) = active_volume::deferred_ip_debt_at(&tr, volume)
            .await
            .map_err(tape)?
        else {
            return Ok(None);
        };
        let saved = active_volume::deferred_checkpoint_history_at(&tr, base)
            .await
            .map_err(tape)?
            .ok_or_else(|| tape(corrupt()))?;
        if saved.namespace != namespace {
            return Err(tape(corrupt()));
        }
        let description = shared_history_description_at(&tr, &saved)
            .await
            .map_err(tape)?
            .ok_or_else(|| tape(corrupt()))?;
        if description.updates_ip() || description.dp != committed(base) {
            return Err(tape(corrupt()));
        }
        let raw = tr
            .get(
                &source_key(namespace, volume, saved.request_epoch, saved.operation),
                false,
            )
            .await
            .map_err(CatalogError::from)
            .map_err(tape)?
            .ok_or_else(|| tape(corrupt()))?;
        if raw.len() != 52 || !raw.starts_with(b"SDS1") {
            return Err(tape(corrupt()));
        }
        let group = Group::load_at(
            &tr,
            namespace,
            volume,
            uuid_from(&raw[4..20]).map_err(tape)?,
        )
        .await
        .map_err(tape)?;
        require_authority(&tr, &group, route, epoch, reservation, true)
            .await
            .map_err(tape)?;
        let dp_eod = require_settled_at(&tr, &group).await.map_err(tape)?;
        let serial = group.pending.plan().members()[0]
            .intent()
            .library_serial
            .clone();
        drop(tr);
        let transport = SharedCheckpointTransport::new(device)?;
        {
            let mounted = LtfsVolume::mount_for_deferred_recovery(&transport, reservation)?;
            if mounted.verified_deferred_recovery_index_construct()? != description.dp
                || mounted.recovery().dp.eod != dp_eod
            {
                return Err(TapeError::ReadIntegrity("共享 IP 追平原 DP 不同"));
            }
            let witness = mounted.verify_shared_checkpoint_body(
                group.pending.plan(),
                group.pending.proof(),
                dp_eod,
            )?;
            witness.check(&transport)?;
        }
        if !admit() {
            return Ok(None);
        }
        transport.permit_mutations()?;
        let result = self
            .checkpoint_proven_standalone_shared_ip_maintenance(
                &serial,
                route,
                epoch,
                volume,
                reservation,
                &transport,
                base,
                saved.plan_sha,
                dp_eod,
                admit,
            )
            .await?;
        transport.check()?;
        Ok(result)
    }

    #[cfg(test)]
    pub(crate) async fn checkpoint_deferred_shared_ip_catchup(
        &self,
        packed: &PackedSharedRecords,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        self.fixture_checkpoint_deferred_shared_ip_catchup_after_body(
            packed,
            route,
            epoch,
            reservation,
            device,
            async { Ok(()) },
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn fixture_checkpoint_deferred_shared_ip_catchup_after_body(
        &self,
        packed: &PackedSharedRecords,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        after_body: impl std::future::Future<Output = TapeResult<()>>,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        let original = DeferredSharedReservation::new(packed).map_err(tape)?;
        let first = original.plan().members()[0].intent();
        let (description, dp_eod, plan_sha) = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let group = Group::load_at(
                &tr,
                first.namespace,
                first.volume_id,
                original.plan().group(),
            )
            .await
            .map_err(tape)?;
            if !group.settled || group.pending.fingerprint() != original.fingerprint() {
                return Err(tape(corrupt()));
            }
            require_authority(&tr, &group, route, epoch, reservation, true)
                .await
                .map_err(tape)?;
            let raw = tr
                .get(&original.phase_key(b"checkpoint/"), false)
                .await
                .map_err(CatalogError::from)
                .map_err(tape)?
                .ok_or_else(|| tape(corrupt()))?;
            let description = decode(&group, &raw).map_err(tape)?;
            if description.updates_ip() {
                return Err(tape(corrupt()));
            }
            match active_volume::deferred_ip_debt_at(&tr, first.volume_id)
                .await
                .map_err(tape)?
            {
                Some(debt) if debt == description.dp.into() => {}
                None => {
                    super::super::durable::shared_ip_catchup_description_at(
                        &tr,
                        description.dp.into(),
                    )
                    .await
                    .map_err(tape)?;
                    return Ok(None);
                }
                _ => return Err(tape(corrupt())),
            }
            let dp_eod = require_settled_at(&tr, &group).await.map_err(tape)?;
            (description, dp_eod, Sha256::digest(&raw).into())
        };
        let transport = SharedCheckpointTransport::new(device)?;
        {
            let volume = LtfsVolume::mount_for_deferred_recovery(&transport, reservation)?;
            if volume.verified_deferred_recovery_index_construct()? != description.dp
                || volume.recovery().dp.eod != dp_eod
            {
                return Err(TapeError::ReadIntegrity("共享 IP 追平原 DP 不同"));
            }
            let witness =
                volume.verify_shared_checkpoint_body(original.plan(), original.proof(), dp_eod)?;
            witness.check(&transport)?;
        }
        after_body.await?;
        transport.permit_mutations()?;
        let result = self
            .fixture_checkpoint_shared_ip_maintenance(
                &first.library_serial,
                route,
                epoch,
                first.volume_id,
                reservation,
                &transport,
                description.dp.into(),
                plan_sha,
                dp_eod,
            )
            .await?;
        transport.check()?;
        Ok(result)
    }
}
