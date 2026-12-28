//! Strict original physical plan. Reconciliation never chooses a new target.
use super::*;
use crate::changer::element::{ElementAddressMap, ElementType};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveLocationKind {
    Storage,
    ImportExport,
    Drive,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoveLocation {
    pub address: u16,
    pub kind: MoveLocationKind,
    pub drive_serial: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MovePlan {
    pub version: u8,
    pub barcode: String,
    pub captured_at: String,
    pub map: ElementAddressMap,
    pub source: MoveLocation,
    pub destination: MoveLocation,
    pub home_address: Option<u16>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MovePhase {
    Prepared,
    Unloading,
    Moving,
    Confirmed,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UnloadRejection {
    pub(super) issuer: DeviceClaim,
    pub(super) command: Uuid,
    pub(super) status: u8,
    pub(super) sense: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DriveUnload {
    pub(super) claim: DeviceClaim,
    pub(super) command: Uuid,
    pub(super) volume: Option<Uuid>,
    pub(super) writer_epoch: Option<u64>,
    pub(super) settled: bool,
    // Historical UNLOAD success survives takeover. A new MOVE also
    // needs the current drive owner's observation of this exact mount.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) recheck_required: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) unissued: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) generation: Option<crate::scsi::transport::DriveMountGeneration>,
}

// The drive nominates a command only after checking its own mount.
// The changer must observe this nomination before confirming the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UnloadCheck {
    pub(super) command: Uuid,
    pub(super) verified_by: Option<DeviceClaim>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) verified_version: Option<i64>,
}

impl UnloadCheck {
    const FRESH_MICROS: i64 = 1_000_000;
    pub(super) const FRESH_FOR: std::time::Duration =
        std::time::Duration::from_micros(Self::FRESH_MICROS as u64);

    pub(super) fn pending(command: Uuid) -> Self {
        Self {
            command,
            verified_by: None,
            verified_version: None,
        }
    }

    // Both actors use the same FDB version domain. No cross-node wall clock
    // can cause an expired grant to become valid again.
    pub(super) fn current_owner(self, version: i64) -> Option<DeviceClaim> {
        self.fresh_owner(version, false).map(|(owner, _)| owner)
    }

    // Untagged versions on old unassigned-home grants were taken after
    // capture. Old consumers see the tagged version as expired or overflow.
    // Shared I/E continues to use the original nonnegative version domain.
    pub(super) fn encode_sample_version(sampled: i64) -> Option<i64> {
        i64::MIN
            .checked_add(sampled)
            .filter(|encoded| *encoded <= -Self::FRESH_MICROS)
    }

    pub(super) fn fresh_owner(
        self,
        version: i64,
        unassigned: bool,
    ) -> Option<(DeviceClaim, std::time::Duration)> {
        let stored_version = self.verified_version?;
        let sampled = match unassigned {
            true if stored_version <= -Self::FRESH_MICROS => {
                stored_version.checked_sub(i64::MIN)?
            }
            false if stored_version >= 0 => stored_version,
            _ => return None,
        };
        Some((self.verified_by?, Self::remaining(sampled, version)?))
    }

    pub(super) fn remaining(sampled: i64, version: i64) -> Option<std::time::Duration> {
        let age = u64::try_from(version.checked_sub(sampled)?).ok()?;
        Self::FRESH_FOR
            .checked_sub(std::time::Duration::from_micros(age))
            .filter(|remaining| !remaining.is_zero())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoveExecution {
    pub version: u8,
    pub plan: MovePlan,
    pub phase: MovePhase,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) command: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) unissued_move: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) unload: Option<DriveUnload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) unload_rejection: Option<UnloadRejection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) unload_check: Option<UnloadCheck>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) cancel_requested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) preflight_rejection: Option<String>,
}
impl MovePlan {
    pub fn parse(value: Value) -> Result<Self> {
        let plan: Self = serde_json::from_value(value.clone())
            .map_err(|_| CatalogError::Invalid("搬带计划字段或类型无效"))?;
        if plan.value() != value {
            return Err(CatalogError::Invalid("搬带计划字段缺失"));
        }
        plan.validate()?;
        Ok(plan)
    }
    pub fn value(&self) -> Value {
        serde_json::to_value(self).expect("move plan serializes")
    }
    pub fn validate(&self) -> Result<()> {
        validate_barcode(&self.barcode)?;
        if self.version != 1 || !library_observations::valid_time(&self.captured_at) {
            return Err(CatalogError::Invalid("搬带计划版本或原采样时间无效"));
        }
        let m = &self.map;
        if m.transport_count == 0 || m.storage_count == 0 {
            return Err(CatalogError::Invalid("搬带地址map缺少机械手或存储槽"));
        }
        m.validate_ranges().map_err(CatalogError::Invalid)?;
        for location in [&self.source, &self.destination] {
            let valid = match location.kind {
                MoveLocationKind::Storage => m.contains(ElementType::Storage, location.address),
                MoveLocationKind::ImportExport => {
                    m.contains(ElementType::ImportExport, location.address)
                }
                MoveLocationKind::Drive => m.contains(ElementType::DataTransfer, location.address),
            };
            if !valid
                || (location.kind == MoveLocationKind::Drive) != location.drive_serial.is_some()
            {
                return Err(CatalogError::Invalid("搬带位置与map或驱动身份不符"));
            }
            if let Some(serial) = &location.drive_serial {
                validate_physical_serial(serial)?;
            }
        }
        if self.destination.kind == MoveLocationKind::Drive
            || self
                .home_address
                .is_some_and(|a| !m.contains(ElementType::Storage, a))
        {
            return Err(CatalogError::Invalid("搬带目标或home地址无效"));
        }
        Ok(())
    }
    pub(crate) fn is_direct_drive_export(&self) -> bool {
        self.source.kind == MoveLocationKind::Drive
            && self.destination.kind == MoveLocationKind::ImportExport
    }

    pub(super) fn require_allowed_command(&self) -> Result<()> {
        if self.is_direct_drive_export() {
            return Err(CatalogError::Invalid(
                crate::library::DRIVE_EXPORT_REQUIRES_HOME,
            ));
        }
        Ok(())
    }

    pub(super) fn matches(&self, request: &ManagementRequest) -> Result<()> {
        self.validate()?;
        let change = &request.value()["change"];
        let destination = change["destination"].as_str();
        if change["kind"] != "media-move"
            || change["barcode"] != self.barcode
            || match destination {
                Some("homeslot") => {
                    self.destination.kind != MoveLocationKind::Storage
                        || self.home_address != Some(self.destination.address)
                }
                Some("ieslot") => self.destination.kind != MoveLocationKind::ImportExport,
                _ => true,
            }
        {
            return Err(CatalogError::Invalid("搬带计划与原请求条码或目标不符"));
        }
        Ok(())
    }
}
impl MoveExecution {
    pub(super) fn stopping_preflight(&self) -> bool {
        self.cancel_requested || self.preflight_rejection.is_some()
    }

    pub(super) fn stop_preflight(&mut self, rejection: Option<&str>) {
        self.cancel_requested = rejection.is_none();
        self.preflight_rejection = rejection.map(str::to_owned);
        // Revoke the grant now. Only the drive can acknowledge that it
        // has left the label/writer checks for this nominated command.
        self.unload_check = self.unload_check_command().map(UnloadCheck::pending);
        self.error = None;
    }

    pub(crate) fn unload_verified_by(&self, claim: DeviceClaim) -> bool {
        self.unload_check
            .is_some_and(|check| check.verified_by == Some(claim))
    }

    pub(super) fn unload_refused(&self) -> bool {
        matches!(
            self.error.as_deref(),
            Some("authorization_revoked" | "authorization_interrupted")
        )
    }

    pub(super) fn interrupt_unissued_unload(&mut self) {
        // The old changer could have received a refusal without saving it.
        // Never infer non-submission from a change of owner alone.
        if self.unissued_unload_command().is_some() && !self.unload_refused() {
            self.unload_check = None;
            self.error = Some("authorization_interrupted".into());
        }
    }

    pub(crate) fn unissued_unload_command(&self) -> Option<Uuid> {
        self.unload
            .filter(|step| step.unissued)
            .map(|step| step.command)
    }

    pub(crate) fn unload_check_command(&self) -> Option<Uuid> {
        self.unload_check.map(|check| check.command)
    }

    pub(crate) fn unloaded_generation(
        &self,
    ) -> Option<crate::scsi::transport::DriveMountGeneration> {
        self.unload
            .filter(|step| step.settled)
            .and_then(|step| step.generation)
    }

    pub(crate) fn unload_settled(&self) -> bool {
        self.unload.is_some_and(|step| step.settled)
    }

    pub fn parse(value: Value, request: &ManagementRequest) -> Result<Self> {
        let execution: Self = serde_json::from_value(value.clone())
            .map_err(|_| CatalogError::Corrupt("搬带检查点字段或类型无效"))?;
        if serde_json::to_value(&execution).expect("execution serializes") != value {
            return Err(CatalogError::Corrupt("搬带检查点缺少字段"));
        }
        execution
            .plan
            .matches(request)
            .map_err(|_| CatalogError::Corrupt("搬带检查点计划与原请求不符"))?;
        if let Some(proof) = &execution.unload_rejection
            && (execution.phase != MovePhase::Unloading
                || execution.plan.destination.kind != MoveLocationKind::Storage
                || execution.unload.is_none_or(|step| {
                    step.settled || step.unissued || proof.command != step.command
                })
                || proof.issuer.validate().is_err()
                || proof.status != 2
                || crate::scsi::sense::SenseInfo::from_bytes(&proof.sense)
                    .current_condition()
                    .is_none_or(|(key, _, _)| key != 5))
        {
            return Err(CatalogError::Corrupt("卸载拒绝证据与原命令不符"));
        }
        if let Some(step) = execution.unload {
            let original_volume = request.value()["change"]["volume"]
                .as_str()
                .and_then(|value| Uuid::parse_str(value).ok());
            if step.unissued && (step.settled || execution.phase != MovePhase::Unloading)
                || (step.recheck_required && (!step.settled || step.generation.is_none()))
                || step.claim.validate().is_err()
                || step.command.is_nil()
                || step.volume != original_volume
                || step.writer_epoch.is_some_and(|epoch| {
                    step.volume.is_none() || !volume_write_binding::is_drive_epoch(epoch)
                })
                || execution.plan.source.kind != MoveLocationKind::Drive
                || !matches!(execution.phase, MovePhase::Unloading | MovePhase::Moving)
                || step.generation.is_some() && !step.settled
                || execution.phase == MovePhase::Moving && !step.settled
            {
                return Err(CatalogError::Corrupt("搬带卸载检查点与原驱动器或卷不符"));
            }
        }
        if execution.version != 1
            || execution
                .preflight_rejection
                .as_ref()
                .is_some_and(|reason| {
                    execution.cancel_requested || reason.is_empty() || reason.len() > 2048
                })
            || execution.stopping_preflight()
                && (execution.phase != MovePhase::Prepared
                    || execution.plan.source.kind != MoveLocationKind::Drive
                    || execution.plan.destination.kind != MoveLocationKind::Storage
                    || execution
                        .unload_check
                        .is_some_and(|c| c.verified_by.is_some()))
            || execution.unload_check.is_some_and(|check| {
                !(execution.phase == MovePhase::Prepared
                    || (execution.phase == MovePhase::Unloading
                        && execution
                            .unload
                            .is_some_and(|step| step.unissued && step.command == check.command)))
                    || execution.plan.source.kind != MoveLocationKind::Drive
                    || execution.plan.destination.kind != MoveLocationKind::Storage
                    || check.command.is_nil()
                    || check.verified_version.is_some() && check.verified_by.is_none()
                    || check
                        .verified_by
                        .is_some_and(|owner| owner.validate().is_err() || execution.error.is_some())
            })
            || execution.unissued_move.is_some_and(|id| {
                id.is_nil()
                    || execution.phase != MovePhase::Unloading
                    || execution.unloaded_generation().is_none()
                    || execution.plan.destination.kind != MoveLocationKind::Storage
            })
            || execution
                .error
                .as_ref()
                .is_some_and(|s| s.is_empty() || s.len() > 2048)
            || execution
                .command
                .is_some_and(|id| id.is_nil() || execution.phase != MovePhase::Moving)
            || (execution.phase == MovePhase::Unloading
                && execution.plan.source.kind != MoveLocationKind::Drive)
            || (execution.phase == MovePhase::Moving
                && execution.plan.source == execution.plan.destination)
        {
            return Err(CatalogError::Corrupt("搬带检查点版本、阶段或诊断无效"));
        }
        Ok(execution)
    }
    pub fn value(&self) -> Value {
        serde_json::to_value(self).expect("execution serializes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn offline_changer_cannot_leave_a_permanent_unload_grant() {
        let owner = DeviceClaim { node: 1, round: 2 };
        let mut check = UnloadCheck {
            command: Uuid::new_v4(),
            verified_by: Some(owner),
            verified_version: Some(2000),
        };
        assert_eq!(check.current_owner(1999), None);
        assert_eq!(check.current_owner(2000), Some(owner));
        assert_eq!(check.current_owner(1_001_999), Some(owner));
        assert_eq!(check.current_owner(1_002_000), None);
        assert_eq!(check.fresh_owner(2000, true), None);

        let tagged = UnloadCheck::encode_sample_version(2000).unwrap();
        check.verified_version = Some(tagged);
        assert_eq!(check.current_owner(2000), None);
        assert_eq!(check.fresh_owner(1999, true), None);
        assert_eq!(
            check.fresh_owner(1_001_999, true),
            Some((owner, std::time::Duration::from_micros(1)))
        );
        assert_eq!(check.fresh_owner(1_002_000, true), None);
        // Older consumers subtract the persisted version directly.
        assert!(0_i64.checked_sub(tagged).is_none_or(|age| age >= 1_000_000));
        assert!(2000_i64.checked_sub(tagged).is_none());
        assert_eq!(UnloadCheck::encode_sample_version(-1), None);
        assert_eq!(UnloadCheck::encode_sample_version(i64::MAX), None);

        check.verified_version = None;
        assert_eq!(check.current_owner(2000), None);
    }

    fn plan() -> MovePlan {
        MovePlan {
            version: 1,
            barcode: "TEST01L8".into(),
            captured_at: "2026-11-06T00:00:00.000000000Z".into(),
            map: ElementAddressMap {
                transport_start: 0,
                transport_count: 1,
                storage_start: 1001,
                storage_count: 35,
                ie_start: 101,
                ie_count: 5,
                dt_start: 1,
                dt_count: 2,
            },
            source: MoveLocation {
                address: 1001,
                kind: MoveLocationKind::Storage,
                drive_serial: None,
            },
            destination: MoveLocation {
                address: 101,
                kind: MoveLocationKind::ImportExport,
                drive_serial: None,
            },
            home_address: Some(1001),
        }
    }
    #[test]
    fn move_plan_rejects_wrong_address_spaces_missing_fields_and_plan_drift() {
        let p = plan();
        assert_eq!(MovePlan::parse(p.value()).unwrap(), p);
        for field in ["home_address", "barcode", "captured_at", "map"] {
            let mut value = p.value();
            value.as_object_mut().unwrap().remove(field);
            assert!(MovePlan::parse(value).is_err());
        }
        let mut value = p.value();
        value["unexpected"] = json!(true);
        assert!(MovePlan::parse(value).is_err());
        let mut bad = p.clone();
        bad.map.ie_start = 1001;
        assert!(bad.validate().is_err());
        let mut bad = p.clone();
        bad.map.storage_start = 65535;
        assert!(bad.validate().is_err());
        let mut bad = p.clone();
        bad.destination.address = 1;
        assert!(bad.validate().is_err());
        let mut bad = p.clone();
        bad.source.kind = MoveLocationKind::Drive;
        bad.source.address = 1;
        assert!(bad.validate().is_err());
        bad.source.drive_serial = Some("DRIVE01".into());
        bad.validate().unwrap();
        let mut bad = p.clone();
        bad.home_address = Some(101);
        assert!(bad.validate().is_err());
        let ns = Uuid::new_v4();
        let r=ManagementRequest::parse(json!({"version":1,"library":"LIB01","namespace":ns.to_string(),"epoch":1,"operation":Uuid::new_v4().to_string(),"change":{"kind":"media-move","pool":null,"volume":null,"revision":null,"barcode":"TEST01L8","destination":"ieslot"}})).unwrap();
        p.matches(&r).unwrap();
        let mut bad = p.clone();
        bad.barcode = "TEST02L8".into();
        assert!(bad.matches(&r).is_err());
    }
}
