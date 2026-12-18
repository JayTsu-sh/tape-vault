//! Selection and proof of the original native assignment position.
use super::management::changer_snapshot::Snapshot;
use crate::changer::element::ElementType;
use crate::error::{Result, TapeError};
use crate::managed_catalog::{AssignPlan, ManagementRequest};
use crate::scsi::transport::ScsiTransport;
use crate::tape::commands::TapeDrive;

fn refused(detail: impl Into<String>) -> TapeError {
    TapeError::Refused {
        reason: detail.into(),
    }
}
pub(super) fn all_partitions_blank(device: &dyn ScsiTransport) -> Result<bool> {
    let drive = TapeDrive::new(device);
    let mut buffer = vec![0; crate::ltfs::volume::DEFAULT_BLOCK_SIZE as usize];
    for partition in 0..drive.defined_partitions()? {
        drive.locate(partition, 0, true)?;
        match drive.read_block(&mut buffer) {
            Err(TapeError::ScsiCommand {
                sense_key: 0x08, ..
            }) => {}
            Err(error) => return Err(error),
            Ok(_) => return Ok(false),
        }
    }
    Ok(true)
}
pub(in crate::daemon) fn nonforce_empty(
    device: &dyn ScsiTransport,
    budget: &crate::ltfs::recovery::RecoveryBudget,
) -> Result<bool> {
    match crate::ltfs::volume::probe_format(device)? {
        crate::ltfs::volume::FormatProbe::Blank => all_partitions_blank(device),
        crate::ltfs::volume::FormatProbe::Ltfs => {
            let label = crate::ltfs::volume::read_label_only(device)?;
            crate::ltfs::recovery::probe_empty_volume(&TapeDrive::new(device), &label, budget)
        }
        crate::ltfs::volume::FormatProbe::Foreign(_) => Ok(false),
    }
}
pub(in crate::daemon) fn plan_with_policy(
    snapshot: &Snapshot,
    request: &ManagementRequest,
    revision: u64,
    resources: Option<&crate::logical_library::LogicalLibraryResources>,
    tape_allowed: impl Fn(&str) -> bool,
    drive_allowed: impl Fn(&str) -> bool,
) -> Result<AssignPlan> {
    snapshot.robot()?;
    let barcode = request.value()["change"]["barcode"]
        .as_str()
        .expect("barcode");
    let source = snapshot.barcode(barcode)?;
    if source.is_cleaning() || source.element_type == ElementType::ImportExport {
        return Err(refused("分配拒绝清洗带及I/E槽磁带；数据带须先移回home"));
    }
    Snapshot::enabled(source, source.element_type != ElementType::DataTransfer)?;
    let home = match source.element_type {
        ElementType::Storage => source.address,
        ElementType::DataTransfer => source
            .source_address
            .ok_or_else(|| refused("已装带缺少可信home来源"))?,
        _ => return Err(refused("分配源不是存储槽或已知驱动器")),
    };
    if !tape_allowed(barcode) {
        return Err(refused("原磁带被运维策略禁止"));
    }
    let drive = if source.element_type == ElementType::DataTransfer {
        source
    } else {
        snapshot
            .rows
            .iter()
            .filter(|e| e.element_type == ElementType::DataTransfer && !e.full)
            .filter(|e| Snapshot::enabled(e, true).is_ok())
            .filter(|e| {
                e.drive_serial().is_some_and(|s| {
                    drive_allowed(s)
                        && resources.is_none_or(|r| r.drives.iter().any(|drive| drive == s))
                })
            })
            .min_by_key(|e| e.address)
            .ok_or_else(|| refused("请求范围内没有允许装载的空驱动器"))?
    };
    Snapshot::enabled(drive, source.address != drive.address)?;
    if !drive.drive_serial().is_some_and(drive_allowed) {
        return Err(refused("原驱动器被运维策略禁止"));
    }
    let plan = AssignPlan {
        version: 1,
        barcode: barcode.into(),
        captured_at: snapshot.observation["observed_at"]
            .as_str()
            .expect("time")
            .into(),
        map: snapshot.map.clone(),
        source: Snapshot::location(source)?,
        drive: Snapshot::location(drive)?,
        home_address: home,
        pool_revision: revision,
    };
    plan.validate().map_err(|e| refused(e.to_string()))?;
    Ok(plan)
}
pub(in crate::daemon) fn reconcile(snapshot: &Snapshot, plan: &AssignPlan) -> Result<bool> {
    if snapshot.map != plan.map {
        return Err(refused("地址map改变，保留原分配计划"));
    }
    snapshot.robot()?;
    let actual = snapshot.barcode(&plan.barcode)?;
    if actual.is_cleaning() {
        return Err(refused("原条码被识别为清洗带"));
    }
    Snapshot::enabled(actual, actual.element_type != ElementType::DataTransfer)?;
    let drive = snapshot.at(plan.drive.address)?;
    if Snapshot::location(drive)? != plan.drive {
        return Err(refused("原目标驱动器身份改变"));
    }
    if actual.address == plan.drive.address {
        if plan.source.address != plan.drive.address
            && !Snapshot::confirmed_empty(snapshot.at(plan.source.address)?)
        {
            return Err(refused("无法确认原源位置为空，须核对原装载结果"));
        }
        return Ok(true);
    }
    if actual.address != plan.source.address || drive.full {
        return Err(refused("原条码或原驱动器位置与分配计划冲突"));
    }
    Snapshot::enabled(drive, true)?;
    Ok(false)
}
