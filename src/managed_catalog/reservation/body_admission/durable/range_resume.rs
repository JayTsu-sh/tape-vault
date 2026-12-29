//! Exact original concurrent Range plans and restricted cold continuation.
//! A plan commits logical bytes, not physical progress. A resume row exists
//! only after a fenced predecessor, exact EOD, readback and WFM0.
use super::debt::IndexDebt;
use super::*;
use crate::error::TapeError;
use crate::scsi::reservation::ReservationKey;
use serde::{Deserialize, Serialize};

pub(crate) const MAX_RANGE_PARTS: usize = 8;
const PLAN_SUBTYPE: u8 = 21;
const RESUME_SUBTYPE: u8 = 22;
const MAX_RECORD: usize = 8192;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OriginalRangePart {
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) digest: [u8; 32],
}

fn range_record_prefix(namespace: Uuid, subtype: u8) -> Vec<u8> {
    let mut key = key(BODY_LAYOUT_KIND);
    key.extend_from_slice(namespace.as_bytes());
    key.push(subtype);
    key
}

fn range_request_key(request: &ActiveFileRequest, subtype: u8) -> Vec<u8> {
    let mut key = range_record_prefix(request.namespace, subtype);
    key.extend_from_slice(&request.request_epoch.to_be_bytes());
    key.extend_from_slice(request.operation_id.as_bytes());
    key
}

fn plan_key(request: &ActiveFileRequest) -> Vec<u8> {
    range_request_key(request, PLAN_SUBTYPE)
}

fn resume_key(intent: &ActiveFileIntent) -> Vec<u8> {
    range_request_key(&intent.request(), RESUME_SUBTYPE)
}

/// The namespace request floor cannot pass any outstanding original Q or I.
/// Reuse its bounded retention cleanup for both Range records as well.
pub(in crate::managed_catalog) async fn expired_range_record_keys_at(
    tr: &Transaction,
    namespace: Uuid,
    floor: u64,
    limit: usize,
) -> Result<Vec<Vec<u8>>> {
    let mut keys = Vec::new();
    for subtype in [PLAN_SUBTYPE, RESUME_SUBTYPE] {
        if keys.len() == limit {
            break;
        }
        let prefix = range_record_prefix(namespace, subtype);
        let end = [prefix.as_slice(), &floor.to_be_bytes()].concat();
        let range = RangeOption {
            begin: KeySelector::first_greater_or_equal(prefix.clone()),
            end: KeySelector::first_greater_or_equal(end),
            limit: Some(limit - keys.len()),
            ..RangeOption::default()
        };
        let rows = tr.get_range(&range, 1, false).await?;
        for row in rows.iter() {
            if row.key().len() != prefix.len() + 24 {
                return Err(invalid());
            }
            keys.push(row.key().to_vec());
        }
    }
    Ok(keys)
}

fn invalid() -> CatalogError {
    CatalogError::Corrupt("原区间计划或持久前缀不同")
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    request: [u8; 32],
    parts: Vec<OriginalRangePart>,
}

fn encode<T: Serialize>(key: &[u8], record: &T) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(record).map_err(|_| invalid())?;
    if payload.len() + 32 > MAX_RECORD {
        return Err(invalid());
    }
    let mut raw = Sha256::new()
        .chain_update(b"tape-rs/original-range-resume/1")
        .chain_update(key)
        .chain_update(&payload)
        .finalize()
        .to_vec();
    raw.extend_from_slice(&payload);
    Ok(raw)
}

fn decode<T: for<'a> Deserialize<'a> + Serialize>(key: &[u8], raw: &[u8]) -> Result<T> {
    if !(33..=MAX_RECORD).contains(&raw.len()) {
        return Err(invalid());
    }
    let record = serde_json::from_slice(&raw[32..]).map_err(|_| invalid())?;
    if encode(key, &record)? != raw {
        return Err(invalid());
    }
    Ok(record)
}

fn validate_parts(request: &ActiveFileRequest, parts: &[OriginalRangePart]) -> Result<()> {
    request.validate()?;
    if request.expected_version.is_some()
        || request.parent_path != b"/"
        || parts.is_empty()
        || parts.len() > MAX_RANGE_PARTS
    {
        return Err(CatalogError::Invalid("区间计划需要原根目录新文件"));
    }
    let mut next = 0;
    for part in parts {
        if part.start != next || part.end <= part.start || part.end > request.expected_size {
            return Err(CatalogError::Invalid("原区间计划覆盖不同"));
        }
        next = part.end;
    }
    if next != request.expected_size {
        return Err(CatalogError::Invalid("原区间计划长度不同"));
    }
    Ok(())
}

async fn plan_at(tr: &Transaction, request: &ActiveFileRequest) -> Result<Option<Plan>> {
    let key = plan_key(request);
    let Some(raw) = tr.get(&key, false).await? else {
        return Ok(None);
    };
    let plan: Plan = decode(&key, &raw)?;
    validate_parts(request, &plan.parts)?;
    if plan.request != request.fingerprint() {
        return Err(invalid());
    }
    Ok(Some(plan))
}

/// Current owner permitted to continue one original Q. The persisted original
/// physical admission and reservation never change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RangeResumeTarget {
    pub(crate) request: ActiveFileRequest,
    pub(crate) owner: DriveReadOwner,
    pub(crate) epoch: u64,
    pub(crate) length: u64,
    token: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResumeRecord {
    admission: [u8; 32],
    plan: [u8; 32],
    drive: String,
    node: u8,
    round: u64,
    epoch: u64,
    length: u64,
    end_block: u64,
    prefix_sha256: [u8; 32],
    terminated_reservation: u64,
    token: Uuid,
    issued: bool,
}

impl ResumeRecord {
    fn target(&self, original: &ActiveFileIntent) -> RangeResumeTarget {
        RangeResumeTarget {
            request: original.request(),
            owner: DriveReadOwner {
                drive: self.drive.clone(),
                claim: DeviceClaim {
                    node: self.node,
                    round: self.round,
                },
                volume: original.volume_id,
            },
            epoch: self.epoch,
            length: self.length,
            token: self.token,
        }
    }

    fn reservation(&self) -> ReservationKey {
        DeviceClaim {
            node: self.node,
            round: self.round,
        }
        .reservation()
    }

    fn require(&self, admission: &BodyAppendAdmission, plan: &Plan) -> Result<()> {
        if self.admission != <[u8; 32]>::from(Sha256::digest(admission.encode()))
            || self.plan
                != <[u8; 32]>::from(Sha256::digest(encode(
                    &plan_key(&admission.original.request()),
                    plan,
                )?))
            || self.length == 0
            || self.length >= admission.original.expected_size
            || self.token.is_nil()
            || self.epoch == 0
            || self.terminated_reservation == self.reservation().0
            || !ReservationKey(self.terminated_reservation).is_ours()
            || self.end_block
                != admission.start_block + self.length / u64::from(admission.block_size)
            || !plan.parts.iter().any(|part| part.end == self.length)
            || !self.length.is_multiple_of(u64::from(admission.block_size))
        {
            return Err(invalid());
        }
        Ok(())
    }
}

async fn resume_at(
    tr: &Transaction,
    admission: &BodyAppendAdmission,
    plan: &Plan,
) -> Result<Option<ResumeRecord>> {
    let key = resume_key(&admission.original);
    let Some(raw) = tr.get(&key, false).await? else {
        return Ok(None);
    };
    let record: ResumeRecord = decode(&key, &raw)?;
    record.require(admission, plan)?;
    Ok(Some(record))
}

async fn open_singleton_at(
    tr: &Transaction,
    intent: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: ReservationKey,
) -> Result<Option<(BodyAppendAdmission, Plan)>> {
    let Some(plan) = plan_at(tr, &intent.request()).await? else {
        return Ok(None);
    };
    let group = deferred_volume_rows(tr, intent).await?;
    let [admission] = group.as_slice() else {
        return Ok(None);
    };
    // Initial continuation supports one root-file group and bounded legacy
    // digest pages. Existing mixed groups and large paged bodies remain held.
    if admission.original != *intent
        || !admission.frontier_group
        || admission.sequence() != Some(0)
        || admission.original.expected_size > MAX_UPLOAD_DIGEST_BYTES
        || admission.block_size as usize != crate::tape::commands::BATCH_RECORD_BYTES
        || group_manifest_exists(tr, intent).await?
        || member_evidence_exists(tr, intent).await?
    {
        return Ok(None);
    }
    let ns = volume_write_binding::require_deferred_checkpoint_writer_at(
        tr,
        &intent.library_serial,
        route,
        epoch,
        intent.volume_id,
        reservation,
    )
    .await?;
    let (scan, index) =
        active_volume::observed_at(tr, &intent.library_serial, intent.volume_id).await?;
    if ns != intent.namespace
        || index != admission.index
        || scan.id != intent.volume_scan_id
        || route != admission.route
        || active_volume::recovery_active(tr, intent.volume_id).await?
    {
        return Err(invalid());
    }
    require_open_group_at(tr, &[admission]).await?;
    Ok(Some((admission.clone(), plan)))
}

impl ManagedCatalog {
    #[cfg(test)]
    pub(crate) async fn fixture_range_plan_count(&self, namespace: Uuid) -> Result<usize> {
        let tr = self.db.create_trx()?;
        let rows = read_page(
            &tr,
            &range_record_prefix(namespace, PLAN_SUBTYPE),
            None,
            1000,
            true,
        )
        .await?;
        if rows.next.is_some() {
            return Err(invalid());
        }
        Ok(rows.items.len())
    }

    pub(crate) async fn remember_range_plan(
        &self,
        route: ActiveLibraryRoute,
        request: &ActiveFileRequest,
        parts: &[OriginalRangePart],
    ) -> Result<()> {
        validate_parts(request, parts)?;
        let key = plan_key(request);
        let value = encode(
            &key,
            &Plan {
                request: request.fingerprint(),
                parts: parts.to_vec(),
            },
        )?;
        self.db
            .run(|tr, _| {
                let key = &key;
                let value = &value;
                async move {
                    requests::retry_result(
                        async {
                            let namespace = routing::require_expected_active_namespace(
                                &tr,
                                &request.library_serial,
                                Some(route),
                            )
                            .await?;
                            if namespace != request.namespace {
                                return Err(invalid());
                            }
                            if let Some(saved) = tr.get(key, false).await? {
                                if saved.as_ref() != value {
                                    return Err(CatalogError::IdempotencyMismatch);
                                }
                                return Ok(());
                            }
                            if active_file_attempt_at(&tr, request).await?.is_some()
                                || tr
                                    .get(
                                        &op_key(
                                            namespace,
                                            request.request_epoch,
                                            request.operation_id,
                                        ),
                                        false,
                                    )
                                    .await?
                                    .is_some()
                                || requests::window(&tr, namespace).await?.accepting
                                    != request.request_epoch
                            {
                                return Err(CatalogError::Incomplete);
                            }
                            tr.set(key, value);
                            Ok(())
                        }
                        .await,
                    )
                }
            })
            .await?
    }

    pub(crate) async fn check_range_plan(
        &self,
        route: ActiveLibraryRoute,
        request: &ActiveFileRequest,
        parts: &[OriginalRangePart],
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let namespace =
            routing::require_expected_active_namespace(&tr, &request.library_serial, Some(route))
                .await?;
        if namespace != request.namespace {
            return Err(invalid());
        }
        if let Some(plan) = plan_at(&tr, request).await?
            && plan.parts != parts
        {
            return Err(CatalogError::IdempotencyMismatch);
        }
        Ok(())
    }

    pub(crate) async fn range_resume_target(
        &self,
        route: ActiveLibraryRoute,
        request: &ActiveFileRequest,
    ) -> Result<Option<RangeResumeTarget>> {
        let tr = self.db.create_trx()?;
        let Some(intent) = active_file_attempt_at(&tr, request).await? else {
            return Ok(None);
        };
        let Some(plan) = plan_at(&tr, request).await? else {
            return Ok(None);
        };
        let group = deferred_volume_rows(&tr, &intent).await?;
        let [admission] = group.as_slice() else {
            return Ok(None);
        };
        if admission.original != intent || group_manifest_exists(&tr, &intent).await? {
            return Ok(None);
        }
        let Some(saved) = resume_at(&tr, admission, &plan).await? else {
            return Ok(None);
        };
        if saved.issued {
            return Ok(None);
        }
        if open_singleton_at(&tr, &intent, route, saved.epoch, saved.reservation())
            .await?
            .is_none()
        {
            return Ok(None);
        }
        Ok(Some(saved.target(&intent)))
    }
}

struct VerifyRange {
    digests: body_layouts::DeferredUploadDigests<std::io::Empty>,
    part_hash: Sha256,
    offset: u64,
    part: usize,
    plan: Plan,
    segments: segment_proof::Proof,
}

impl VerifyRange {
    fn new(intent: &ActiveFileIntent, plan: Plan, segments: segment_proof::Proof) -> Result<Self> {
        Ok(Self {
            digests: body_layouts::DeferredUploadDigests::new(
                std::io::empty(),
                intent.expected_size,
                intent.expected_digest,
            )?,
            part_hash: Sha256::new(),
            offset: 0,
            part: 0,
            plan,
            segments,
        })
    }

    fn observe(&mut self, bytes: &[u8]) -> crate::error::Result<()> {
        let bad = || TapeError::ReadIntegrity("原区间前缀或续传承诺摘要不同");
        let part = self.plan.parts.get(self.part).ok_or_else(bad)?;
        self.offset = self
            .offset
            .checked_add(bytes.len() as u64)
            .ok_or_else(bad)?;
        if self.offset > part.end {
            return Err(bad());
        }
        self.digests.observe(bytes)?;
        self.part_hash.update(bytes);
        let record = crate::tape::commands::BATCH_RECORD_BYTES as u64;
        if self.offset.is_multiple_of(record)
            && let Some(expected) = self
                .segments
                .records
                .get((self.offset / record - 1) as usize)
            && self.digests.chunk_prefix() != *expected
        {
            return Err(bad());
        }
        if self.offset == part.end {
            if <[u8; 32]>::from(std::mem::take(&mut self.part_hash).finalize()) != part.digest {
                return Err(bad());
            }
            self.part += 1;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<body_layouts::VerifiedDeferredDigests> {
        if self.part != self.plan.parts.len()
            || self.segments.records.len() as u64 * crate::tape::commands::BATCH_RECORD_BYTES as u64
                > self.offset
        {
            return Err(invalid());
        }
        self.digests.segment_seal = self.segments.seal;
        self.digests.finish()
    }
}

fn tape_catalog(error: CatalogError) -> TapeError {
    TapeError::Catalog(error.to_string())
}

impl ManagedCatalog {
    /// Recovery-only per-command FDB gate. It binds both the current owner
    /// and the exact previous physical attempt whose tasks were terminated.
    pub(crate) async fn require_range_probe_writer(
        &self,
        intent: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        terminated: ReservationKey,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let (admission, plan) = open_singleton_at(&tr, intent, route, epoch, reservation)
            .await?
            .ok_or(CatalogError::OwnerFenced)?;
        let previous = resume_at(&tr, &admission, &plan).await?;
        if previous
            .as_ref()
            .map_or(admission.reservation, ResumeRecord::reservation)
            != terminated
        {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(())
    }

    /// Only the actor that actually observed a successful predecessor abort
    /// or a proven drained rekey can call this continuation probe.
    pub(crate) async fn recover_range_prefix(
        &self,
        intent: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        owner: &DriveReadOwner,
        terminated: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> crate::error::Result<Option<RangeResumeTarget>> {
        let reservation = owner.claim.reservation();
        if owner.volume != intent.volume_id
            || terminated == reservation
            || self
                .current_volume_writer(&intent.library_serial, route, owner)
                .await
                .map_err(tape_catalog)?
                != Some(epoch)
        {
            return Ok(None);
        }
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(tape_catalog)?;
        let Some((admission, plan)) = open_singleton_at(&tr, intent, route, epoch, reservation)
            .await
            .map_err(tape_catalog)?
        else {
            return Ok(None);
        };
        let old = resume_at(&tr, &admission, &plan)
            .await
            .map_err(tape_catalog)?;
        if old
            .as_ref()
            .map_or(admission.reservation, ResumeRecord::reservation)
            != terminated
            || plan
                .parts
                .iter()
                .take(plan.parts.len() - 1)
                .any(|part| !part.end.is_multiple_of(u64::from(admission.block_size)))
        {
            return Ok(None);
        }
        let segments = segment_proof::load_at(&tr, &[&admission])
            .await
            .map_err(tape_catalog)?
            .pop()
            .ok_or_else(|| tape_catalog(invalid()))?;
        let admission_fingerprint = Sha256::digest(admission.encode()).into();
        let plan_fingerprint =
            Sha256::digest(encode(&plan_key(&intent.request()), &plan).map_err(tape_catalog)?)
                .into();
        drop(tr);
        let mut volume = LtfsVolume::mount_for_deferred_recovery(device, reservation)?;
        let end = volume.recovery().dp.eod;
        let Some(blocks) = end.checked_sub(admission.start_block) else {
            return Ok(None);
        };
        let complete = end == admission.end_block;
        let Some(length) = (if complete {
            Some(intent.expected_size)
        } else {
            blocks.checked_mul(u64::from(admission.block_size))
        }) else {
            return Ok(None);
        };
        if volume.block_size() != admission.block_size
            || end > admission.end_block
            || length == 0
            || length > intent.expected_size
            || !plan.parts.iter().any(|part| part.end == length)
            || old.as_ref().is_some_and(|prior| {
                prior.length > length || (!prior.issued && prior.length != length)
            })
        {
            return Ok(None);
        }
        let mut verifier = VerifyRange::new(intent, plan, segments).map_err(tape_catalog)?;
        let mut prefix_sha = Sha256::new();
        let mut prefix_md5 = md5::Md5::new();
        volume.inspect_body_prefix(
            admission.index,
            reservation,
            admission.start_block,
            length,
            |bytes| {
                prefix_sha.update(bytes);
                prefix_md5.update(bytes);
                verifier.observe(bytes)
            },
        )?;
        // Actual EOD must coincide with a complete original range; only now
        // may the known current holder establish the durability barrier.
        if complete {
            let digests = verifier.finish().map_err(tape_catalog)?;
            let witness = volume.persist_recovered_range_prefix(reservation, end)?;
            let path = intent.ltfs_path().map_err(tape_catalog)?;
            volume.register_recovered_range_complete(
                witness,
                &path,
                admission.start_block,
                length,
                prefix_md5,
                prefix_sha,
            )?;
            let file = volume
                .staged_index()
                .find_file(&path)
                .ok_or_else(|| tape_catalog(invalid()))?;
            let prepared =
                physical::prepare_file_node(&path, intent, file).map_err(tape_catalog)?;
            let evidence = DurableBodyEvidence {
                admission: admission.clone(),
                receipt: prepared.receipt,
            };
            let debt = IndexDebt::capture(
                &evidence,
                admission.index,
                volume.index(),
                volume.staged_index(),
                &digests,
            )
            .map_err(tape_catalog)?;
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape_catalog)?;
            let (current, plan) = open_singleton_at(&tr, intent, route, epoch, reservation)
                .await
                .map_err(tape_catalog)?
                .ok_or_else(|| tape_catalog(invalid()))?;
            if current.encode() != admission.encode()
                || resume_at(&tr, &current, &plan)
                    .await
                    .map_err(tape_catalog)?
                    != old
            {
                return Err(tape_catalog(invalid()));
            }
            debt::register_recovered_range_at(
                &tr,
                &evidence,
                &debt,
                &digests,
                route,
                epoch,
                reservation,
            )
            .await
            .map_err(tape_catalog)?;
            tr.clear(&resume_key(intent));
            tr.commit()
                .await
                .map_err(foundationdb::FdbError::from)
                .map_err(CatalogError::from)
                .map_err(tape_catalog)?;
            // The existing recovered-body checkpoint will publish the complete
            // manifest and settle its original physical index obligation.
            return Ok(None);
        }
        volume.persist_recovered_range_prefix(reservation, end)?;
        let record = ResumeRecord {
            admission: admission_fingerprint,
            plan: plan_fingerprint,
            drive: owner.drive.clone(),
            node: owner.claim.node,
            round: owner.claim.round,
            epoch,
            length,
            end_block: volume.recovery().dp.eod,
            prefix_sha256: prefix_sha.finalize().into(),
            terminated_reservation: terminated.0,
            token: Uuid::new_v4(),
            issued: false,
        };
        self.db
            .run(|tr, _| {
                let record = &record;
                let old = &old;
                async move {
                    requests::retry_result(
                        async {
                            let (admission, plan) =
                                open_singleton_at(&tr, intent, route, epoch, reservation)
                                    .await?
                                    .ok_or_else(invalid)?;
                            record.require(&admission, &plan)?;
                            let saved = resume_at(&tr, &admission, &plan).await?;
                            if saved.as_ref() == Some(record) {
                                return Ok(());
                            }
                            if saved != *old {
                                return Err(invalid());
                            }
                            let key = resume_key(intent);
                            tr.set(&key, &encode(&key, record)?);
                            Ok(())
                        }
                        .await,
                    )
                }
            })
            .await
            .map_err(CatalogError::from)
            .map_err(tape_catalog)?
            .map_err(tape_catalog)?;
        Ok(Some(record.target(intent)))
    }

    async fn require_range_target_at(
        tr: &Transaction,
        route: ActiveLibraryRoute,
        target: &RangeResumeTarget,
        issued: bool,
    ) -> Result<(BodyAppendAdmission, Plan, ResumeRecord)> {
        let intent = active_file_attempt_at(tr, &target.request)
            .await?
            .ok_or_else(invalid)?;
        let (admission, plan) = open_singleton_at(
            tr,
            &intent,
            route,
            target.epoch,
            target.owner.claim.reservation(),
        )
        .await?
        .ok_or_else(invalid)?;
        let saved = resume_at(tr, &admission, &plan)
            .await?
            .ok_or_else(invalid)?;
        if saved.token != target.token
            || saved.length != target.length
            || saved.epoch != target.epoch
            || saved.drive != target.owner.drive
            || saved.reservation() != target.owner.claim.reservation()
            || target.owner.volume != intent.volume_id
            || saved.issued != issued
        {
            return Err(CatalogError::OwnerFenced);
        }
        Ok((admission, plan, saved))
    }

    pub(crate) async fn require_range_resume_writer(
        &self,
        route: ActiveLibraryRoute,
        target: &RangeResumeTarget,
        issued: bool,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        Self::require_range_target_at(&tr, route, target, issued).await?;
        Ok(())
    }
}

impl ManagedCatalog {
    /// One claimant may issue the original suffix. A failed or unknown claim
    /// commit is never treated as permission to continue on this actor.
    pub(crate) async fn claim_range_resume(
        &self,
        route: ActiveLibraryRoute,
        target: &RangeResumeTarget,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let (admission, _, mut saved) =
            Self::require_range_target_at(&tr, route, target, false).await?;
        saved.issued = true;
        let key = resume_key(&admission.original);
        tr.set(&key, &encode(&key, &saved)?);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }

    /// Registered suffix bytes are bound to the original Q, original full
    /// commitment, original physical extent and current recovery authority.
    /// No generic fresh admission or ordinary writable mount is created.
    pub(crate) async fn append_range_resume(
        &self,
        route: ActiveLibraryRoute,
        target: &RangeResumeTarget,
        device: &dyn crate::scsi::transport::ScsiTransport,
        source: impl std::io::Read,
    ) -> crate::error::Result<u64> {
        use md5::Md5;
        let key = target.owner.claim.reservation();
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(tape_catalog)?;
        let (admission, plan, saved) = Self::require_range_target_at(&tr, route, target, true)
            .await
            .map_err(tape_catalog)?;
        let intent = &admission.original;
        let segments = segment_proof::load_at(&tr, &[&admission])
            .await
            .map_err(tape_catalog)?
            .pop()
            .ok_or_else(|| tape_catalog(invalid()))?;
        drop(tr);
        let mut verifier = VerifyRange::new(intent, plan, segments).map_err(tape_catalog)?;
        let mut md5 = Md5::new();
        let mut sha = Sha256::new();
        let mut volume = LtfsVolume::mount_for_deferred_recovery(device, key)?;
        if volume.block_size() != admission.block_size {
            return Err(TapeError::ReadIntegrity("原区间续传介质块大小不同"));
        }
        volume.inspect_body_prefix(
            admission.index,
            key,
            admission.start_block,
            saved.length,
            |bytes| {
                md5.update(bytes);
                sha.update(bytes);
                verifier.observe(bytes)
            },
        )?;
        if <[u8; 32]>::from(sha.clone().finalize()) != saved.prefix_sha256
            || volume.recovery().dp.eod != saved.end_block
        {
            return Err(TapeError::ReadIntegrity("原区间持久前缀重读不同"));
        }
        let path = intent.ltfs_path().map_err(tape_catalog)?;
        let ContentDigest::Sha256(expected) = intent.expected_digest else {
            return Err(tape_catalog(invalid()));
        };
        volume.append_recovered_range_suffix(
            key,
            admission.start_block,
            saved.length,
            intent.expected_size,
            source,
            |bytes| verifier.observe(bytes),
            &path,
            md5,
            sha,
            expected,
        )?;
        let digests = verifier.finish().map_err(tape_catalog)?;
        let file = volume
            .staged_index()
            .find_file(&path)
            .ok_or_else(|| tape_catalog(invalid()))?;
        let prepared = physical::prepare_file_node(&path, intent, file).map_err(tape_catalog)?;
        let evidence = DurableBodyEvidence {
            admission: admission.clone(),
            receipt: prepared.receipt,
        };
        let debt = IndexDebt::capture(
            &evidence,
            admission.index,
            volume.index(),
            volume.staged_index(),
            &digests,
        )
        .map_err(tape_catalog)?;
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(tape_catalog)?;
        let (current, _, current_saved) = Self::require_range_target_at(&tr, route, target, true)
            .await
            .map_err(tape_catalog)?;
        if current.encode() != admission.encode() || current_saved != saved {
            return Err(tape_catalog(invalid()));
        }
        debt::register_recovered_range_at(
            &tr,
            &evidence,
            &debt,
            &digests,
            route,
            target.epoch,
            key,
        )
        .await
        .map_err(tape_catalog)?;
        tr.clear(&resume_key(intent));
        tr.commit()
            .await
            .map_err(foundationdb::FdbError::from)
            .map_err(CatalogError::from)
            .map_err(tape_catalog)?;
        let versions = self
            .publish_ordered_group_inner(
                intent,
                &[(evidence, debt)],
                Some((route, target.epoch, key)),
            )
            .await
            .map_err(tape_catalog)?;
        match versions.as_slice() {
            [PublishOutcome::Applied(version) | PublishOutcome::AlreadyApplied(version)] => {
                Ok(*version)
            }
            _ => Err(tape_catalog(invalid())),
        }
    }
}
