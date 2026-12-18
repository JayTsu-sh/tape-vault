//! Read-only physical facts for an original persisted reclaim attempt.
//! No cancellation, catalog mutation, writable volume or repair capability.
use crate::daemon::executor::OriginalAttemptProbeIo;
use crate::error::{Result, TapeError};
use crate::ltfs::label::LtfsLabel;
use crate::ltfs::recovery::{
    self, CapturedIndexSource, IndexCandidate, IndexSourceIdentity, IndexSourceScope,
    RecoveryBudget, RecoveryReport, TailKind,
};
use crate::ltfs::volume::{CommittedIndexConstruct, read_label_pair};
use crate::managed_catalog::OriginalAttemptObservation;
use crate::scsi::reservation::ReservationKey;
use crate::scsi::transport::ScsiTransport;
use crate::tape::commands::TapeDrive;
use uuid::Uuid;

pub(in crate::daemon) struct CapturedAttemptEvidence {
    binding: AttemptBinding,
    facts: PhysicalFacts,
}
impl CapturedAttemptEvidence {
    pub(in crate::daemon) fn label(&self) -> &LtfsLabel {
        &self.facts.label
    }
    pub(in crate::daemon) fn report(&self) -> &RecoveryReport {
        &self.facts.report
    }
    pub(in crate::daemon) fn base(&self) -> &CapturedIndexSource {
        &self.facts.base
    }
    /// A captured current source is a physical fact, never an S4 verdict.
    /// The report retains IP debt and every original tail/chain restriction.
    pub(in crate::daemon) fn current(&self) -> Option<&CapturedIndexSource> {
        self.facts.current.as_ref()
    }
    pub(in crate::daemon) fn require_scope(
        &self,
        scope: &OriginalAttemptObservation,
    ) -> Result<()> {
        if self.binding.scope != ScopeBinding::from_scope(scope) {
            return Err(restricted("原attempt观察证据不属于当前完整持久范围"));
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
struct ScopeBinding {
    digest: [u8; 32],
    parent: serde_json::Value,
    namespace: Uuid,
    group: Uuid,
    attempt: Uuid,
    batch: Uuid,
    owner: u64,
    issuing_epoch: u64,
    drive: String,
    volume: Uuid,
    barcode: String,
    base: Vec<u8>,
    base_eod: u64,
}
impl ScopeBinding {
    fn from_scope(scope: &OriginalAttemptObservation) -> Self {
        Self {
            digest: scope.binding_digest(),
            parent: scope.parent().intent().clone(),
            namespace: scope.namespace(),
            group: scope.group_id(),
            attempt: scope.attempt_id(),
            batch: scope.batch_id(),
            owner: scope.owner(),
            issuing_epoch: scope.issuing_execution_epoch(),
            drive: scope.destination_drive_serial().into(),
            volume: scope.destination_volume(),
            barcode: scope.destination_barcode().into(),
            base: scope.base_source().to_bytes(),
            base_eod: scope.base_dp_eod(),
        }
    }
}
struct AttemptBinding {
    scope: ScopeBinding,
    device: String,
    key: ReservationKey,
}
struct PhysicalFacts {
    label: LtfsLabel,
    report: RecoveryReport,
    base: CapturedIndexSource,
    current: Option<CapturedIndexSource>,
}

fn restricted(reason: impl Into<String>) -> TapeError {
    TapeError::RecoveryRestricted {
        reason: reason.into(),
    }
}

/// The sole production entry takes the executor's read-only original-attempt
/// capability, including after takeover with an older immutable issuing epoch.
pub(in crate::daemon) async fn probe_original_attempt(
    io: &OriginalAttemptProbeIo<'_>,
    budget: &RecoveryBudget,
) -> Result<CapturedAttemptEvidence> {
    let scope = io.scope();
    if !io.key().is_ours()
        || scope.owner() == 0
        || io.transport().execution_guard().map(|guard| guard.0) != Some(io.key().round())
    {
        return Err(restricted("原attempt探测缺少当前owner/PR/多数派设备守卫"));
    }
    let binding = AttemptBinding {
        scope: ScopeBinding::from_scope(scope),
        device: io.transport().identity().into(),
        key: io.key(),
    };
    io.verify()?;
    let facts = capture_facts(
        io.transport(),
        scope.destination_volume(),
        scope.base_source(),
        scope.base_dp_eod(),
        budget,
    )?;
    // Positioning during a fresh probe legitimately advances the handle epoch.
    // Final authority checks only read PR; they cannot renew a changed device.
    finalize_probe_epoch(io.transport(), || io.verify())?;
    if io.transport().identity() != binding.device
        || io.key() != binding.key
        || ScopeBinding::from_scope(io.scope()) != binding.scope
    {
        return Err(restricted("原attempt探测收尾期间设备、轮次或持久范围改变"));
    }
    Ok(CapturedAttemptEvidence { binding, facts })
}

// The production final gate is private: tests can drive the device epoch and
// final verification outcome without creating an opaque scope or IO permit.
fn finalize_probe_epoch(
    device: &dyn ScsiTransport,
    verify: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let completed_epoch = device
        .session_epoch()
        .ok_or_else(|| restricted("原attempt探测收尾缺少设备epoch"))?;
    verify()?;
    if device.session_epoch() != Some(completed_epoch) {
        return Err(restricted("原attempt探测最终核验期间设备epoch改变"));
    }
    Ok(())
}

// Reads facts without granting write access.
fn capture_facts(
    device: &dyn ScsiTransport,
    volume: Uuid,
    expected_base: &IndexSourceIdentity,
    base_eod: u64,
    budget: &RecoveryBudget,
) -> Result<PhysicalFacts> {
    let expected = expected_base.head();
    if expected.volume_uuid != volume
        || expected.location.partition != crate::ltfs::label::PART_DATA
        || expected.location.start_block >= base_eod
    {
        return Err(restricted("原attempt的base卷、数据分区或EOD范围非法"));
    }
    let label = read_label_pair(device)?;
    if label.volume_uuid != volume {
        return Err(restricted("原attempt探测装入了其他卷"));
    }
    let mut report = recovery::recover(device, &label, budget)?;
    require_report(&report)?;
    let before = ReportStamp::from_report(&report);
    let base = recovery::capture_recorded_index_source(
        &TapeDrive::new(device),
        &label,
        expected_base,
        budget,
    )?;
    if base.scope() != IndexSourceScope::Recorded
        || base.identity()?.to_bytes() != expected_base.to_bytes()
        || base.construct_end() != base_eod
        || base_eod > report.dp.eod
    {
        return Err(restricted(
            "原attempt的Recorded base完整身份或实际闭合EOD不符",
        ));
    }
    // Dirty T1/T2 cannot enter the clean-current helper. IP damage/debt stays
    // visible in report; current Some is never classified as committed here.
    let current = if report.dp.tail == TailKind::Complete
        && report.ip.tail == TailKind::Complete
        && !report.ip_ahead()
    {
        let current =
            recovery::capture_complete_index_source(&TapeDrive::new(device), &label, budget)?;
        require_current(&current, &report)?;
        Some(current)
    } else {
        None
    };
    let after = recovery::recover(device, &label, budget)?;
    require_report(&after)?;
    if before != ReportStamp::from_report(&after) {
        return Err(restricted("原attempt探测期间DP/IP卷头、尾部或EOD改变"));
    }
    if read_label_pair(device)?.to_xml()? != label.to_xml()? {
        return Err(restricted("原attempt探测期间双分区卷标改变"));
    }
    report
        .notes
        .push("原attempt探测仅返回物理事实；Current不构成完整S4、NoCommit或修尾授权".into());
    Ok(PhysicalFacts {
        label,
        report,
        base,
        current,
    })
}

fn require_report(report: &RecoveryReport) -> Result<()> {
    if let Some(reason) = report.restricted_reason() {
        return Err(restricted(reason));
    }
    if report.dp.partition != 1
        || report.ip.partition != 0
        || report.dp.budget_exhausted
        || report.ip.budget_exhausted
        || !report.chain_ok
        || !report.history_checked
        || report.chain_truncated_by_budget
        || report.dp.last_index.is_none()
        || matches!(
            report.dp.tail,
            TailKind::FakeIndex | TailKind::Unknown | TailKind::EmptyData
        )
        || matches!(report.ip.tail, TailKind::FakeIndex | TailKind::Unknown)
        || report.ip_ahead()
    {
        return Err(restricted("原attempt探测缺少完整受界DP/IP尾部与原历史证明"));
    }
    let dp = report.dp.last_index.as_ref().expect("checked DP candidate");
    if dp
        .end_block
        .checked_add(1)
        .is_none_or(|end| end > report.dp.eod)
    {
        return Err(restricted("原attempt实际DP索引闭合范围超过EOD"));
    }
    Ok(())
}

fn require_current(current: &CapturedIndexSource, report: &RecoveryReport) -> Result<()> {
    let candidate = report
        .dp
        .last_index
        .as_ref()
        .ok_or_else(|| restricted("缺少实际DP卷头"))?;
    let IndexSourceScope::Current {
        dp_eod,
        ip_generation,
        history_truncated: false,
        ..
    } = current.scope()
    else {
        return Err(restricted("原attempt的current捕获不是完整Current证明"));
    };
    if current.construct() != candidate_construct(candidate)
        || current.construct_end() != report.dp.eod
        || dp_eod != report.dp.eod
        || candidate.end_block.checked_add(1) != Some(report.dp.eod)
        || ip_generation
            != report
                .ip
                .last_index
                .as_ref()
                .map(|index| index.index.generation)
    {
        return Err(restricted(
            "原attempt的current捕获与同次report原始卷头/链/闭合边界不符",
        ));
    }
    Ok(())
}

fn candidate_construct(candidate: &IndexCandidate) -> CommittedIndexConstruct {
    CommittedIndexConstruct {
        volume_uuid: candidate.index.volume_uuid,
        generation: candidate.index.generation,
        location: candidate.index.self_location,
        sha256: candidate.construct_sha256,
        incremental: candidate.index.incremental,
    }
}
#[derive(PartialEq, Eq)]
struct ReportStamp {
    dp: ScanStamp,
    ip: ScanStamp,
    chain_ok: bool,
    history_checked: bool,
    chain_depth: u32,
    incremental_depth: u32,
    chain_truncated: bool,
    ip_debt: bool,
    append_ok: bool,
    append_position: Option<u64>,
}
#[derive(PartialEq, Eq)]
struct ScanStamp {
    partition: u8,
    eod: u64,
    tail: TailKind,
    budget_exhausted: bool,
    candidate: Option<(CommittedIndexConstruct, u64, u64)>,
}
impl ScanStamp {
    fn from_scan(scan: &recovery::PartitionScan) -> Self {
        Self {
            partition: scan.partition,
            eod: scan.eod,
            tail: scan.tail,
            budget_exhausted: scan.budget_exhausted,
            candidate: scan
                .last_index
                .as_ref()
                .map(|c| (candidate_construct(c), c.start_block, c.end_block)),
        }
    }
}
impl ReportStamp {
    fn from_report(report: &RecoveryReport) -> Self {
        Self {
            dp: ScanStamp::from_scan(&report.dp),
            ip: ScanStamp::from_scan(&report.ip),
            chain_ok: report.chain_ok,
            history_checked: report.history_checked,
            chain_depth: report.chain_depth,
            incremental_depth: report.incremental_depth,
            chain_truncated: report.chain_truncated_by_budget,
            ip_debt: report.ip_debt,
            append_ok: report.append_ok,
            append_position: report.append_position,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EpochDevice(std::cell::Cell<Option<u64>>);
    impl ScsiTransport for EpochDevice {
        fn session_epoch(&self) -> Option<u64> {
            self.0.get()
        }
        fn identity(&self) -> &str {
            "probe-final-epoch-test"
        }
        fn execute_no_data(&self, _: &[u8], _: u32) -> Result<crate::scsi::device::ScsiResult> {
            panic!("private final epoch gate must not issue a CDB")
        }
        fn execute_read(
            &self,
            _: &[u8],
            _: &mut [u8],
            _: u32,
        ) -> Result<crate::scsi::device::ScsiResult> {
            panic!("private final epoch gate must not issue a CDB")
        }
        fn execute_write(
            &self,
            _: &[u8],
            _: &[u8],
            _: u32,
        ) -> Result<crate::scsi::device::ScsiResult> {
            panic!("private final epoch gate must not issue a CDB")
        }
    }

    #[test]
    fn final_epoch_none_to_none_never_releases_probe_evidence() {
        let device = EpochDevice(std::cell::Cell::new(None));
        let verified = std::cell::Cell::new(false);
        let result = finalize_probe_epoch(&device, || {
            verified.set(true);
            Ok(())
        });
        assert!(result.is_err());
        assert!(
            !verified.get(),
            "missing epoch must reject before final verification"
        );
    }

    #[test]
    fn final_epoch_change_during_authority_verification_is_rejected() {
        let device = EpochDevice(std::cell::Cell::new(Some(31)));
        assert!(
            finalize_probe_epoch(&device, || {
                device.0.set(Some(32));
                Ok(())
            })
            .is_err()
        );
    }

    #[test]
    fn final_epoch_disappearing_during_authority_verification_is_rejected() {
        let device = EpochDevice(std::cell::Cell::new(Some(31)));
        assert!(
            finalize_probe_epoch(&device, || {
                device.0.set(None);
                Ok(())
            })
            .is_err()
        );
    }

    #[test]
    fn final_epoch_stable_some_requires_actual_final_verification() {
        let device = EpochDevice(std::cell::Cell::new(Some(31)));
        let verified = std::cell::Cell::new(false);
        finalize_probe_epoch(&device, || {
            verified.set(true);
            Ok(())
        })
        .unwrap();
        assert!(verified.get());
    }

    #[test]
    fn final_epoch_stability_cannot_hide_final_authority_failure() {
        let device = EpochDevice(std::cell::Cell::new(Some(31)));
        let result = finalize_probe_epoch(&device, || {
            Err(TapeError::NotReady("test authority lost".into()))
        });
        assert!(
            matches!(result, Err(TapeError::NotReady(reason)) if reason == "test authority lost")
        );
    }
}
