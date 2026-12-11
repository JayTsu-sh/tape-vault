//! Planning and reconciliation against one complete changer sample.
use crate::changer::element::{ElementAddressMap, ElementStatus, ElementType};
use crate::error::{Result, TapeError};
use crate::managed_catalog::{ManagementRequest, MoveLocation, MoveLocationKind, MovePlan};
use serde_json::Value;

fn refused(reason: impl Into<String>) -> TapeError {
    TapeError::Refused {
        reason: reason.into(),
    }
}

pub(in crate::daemon) struct Snapshot {
    pub(in crate::daemon) map: ElementAddressMap,
    pub(in crate::daemon) rows: Vec<ElementStatus>,
    pub(in crate::daemon) observation: Value,
}
impl Snapshot {
    pub(in crate::daemon) fn at(&self, address: u16) -> Result<&ElementStatus> {
        self.rows
            .iter()
            .find(|e| e.address == address)
            .ok_or_else(|| refused(format!("完整库存缺少元素 {address:#06x}")))
    }
    pub(in crate::daemon) fn barcode(&self, barcode: &str) -> Result<&ElementStatus> {
        self.rows
            .iter()
            .find(|e| e.full && e.volume_tag.as_deref() == Some(barcode))
            .ok_or_else(|| refused(format!("完整库存中未找到条码 {barcode}")))
    }
    pub(in crate::daemon) fn enabled(element: &ElementStatus, access: bool) -> Result<()> {
        if element.exception || element.disabled || access && element.accessible != Some(true) {
            return Err(refused(format!(
                "元素{:#06x}不可移动：Access={:?} Except={} ED={} ASC/ASCQ={:02x}/{:02x}",
                element.address,
                element.accessible,
                element.exception,
                element.disabled,
                element.asc,
                element.ascq,
            )));
        }
        Ok(())
    }
    pub(in crate::daemon) fn location(element: &ElementStatus) -> Result<MoveLocation> {
        let kind = match element.element_type {
            ElementType::Storage => MoveLocationKind::Storage,
            ElementType::ImportExport => MoveLocationKind::ImportExport,
            ElementType::DataTransfer => MoveLocationKind::Drive,
            ElementType::Transport => return Err(refused("机械手中的介质必须先核实原搬带结果")),
        };
        Ok(MoveLocation {
            address: element.address,
            kind,
            drive_serial: element.drive_serial().map(str::to_owned),
        })
    }
    pub(in crate::daemon) fn robot(&self) -> Result<()> {
        for transport in self
            .rows
            .iter()
            .filter(|e| e.element_type == ElementType::Transport)
        {
            Self::enabled(transport, false)?;
            if transport.full {
                return Err(refused("机械手被占用，保留原计划核对"));
            }
        }
        Ok(())
    }
    pub(in crate::daemon) fn plan(
        &self,
        request: &ManagementRequest,
        home: Option<&MovePlan>,
        resources: Option<&crate::logical_library::LogicalLibraryResources>,
    ) -> Result<MovePlan> {
        self.robot()?;
        let barcode = request.value()["change"]["barcode"]
            .as_str()
            .expect("barcode");
        let source = self.barcode(barcode)?;
        if source.is_cleaning() {
            return Err(refused("清洗带不支持运维搬带"));
        }
        Self::enabled(source, source.element_type != ElementType::DataTransfer)?;
        let source_location = Self::location(source)?;
        if home.is_some_and(|h| h.map != self.map) {
            return Err(refused("当前地址map与原home证明不符"));
        }
        let learned = match source.element_type {
            ElementType::Storage => Some(source.address),
            ElementType::DataTransfer => source.source_address.filter(|a| {
                u32::from(*a) >= u32::from(self.map.storage_start)
                    && u32::from(*a)
                        < u32::from(self.map.storage_start) + u32::from(self.map.storage_count)
            }),
            _ => None,
        };
        let home_address = home.and_then(|h| h.home_address).or(learned);
        if learned.zip(home_address).is_some_and(|(a, b)| a != b) {
            return Err(refused("介质当前来源与已保存home不一致"));
        }
        let destination = match request.value()["change"]["destination"].as_str() {
            Some("homeslot") => {
                self.at(home_address.ok_or_else(|| refused("没有可信home，不能任意选择存储槽"))?)?
            }
            Some("ieslot") if source.element_type == ElementType::ImportExport => source,
            Some("ieslot") => self
                .rows
                .iter()
                .filter(|e| e.element_type == ElementType::ImportExport && !e.full)
                .filter(|e| Self::enabled(e, true).is_ok())
                .filter(|e| resources.is_none_or(|r| r.ie_slots.contains(&e.address)))
                .min_by_key(|e| e.address)
                .ok_or_else(|| refused("请求范围内没有可访问的空I/E槽"))?,
            _ => return Err(refused("未知搬带目标")),
        };
        Self::enabled(destination, true)?;
        if destination.full && destination.address != source.address {
            return Err(refused("原定目标槽已占用"));
        }
        let plan = MovePlan {
            version: 1,
            barcode: barcode.into(),
            captured_at: self.observation["observed_at"]
                .as_str()
                .expect("time")
                .into(),
            map: self.map.clone(),
            source: source_location,
            destination: Self::location(destination)?,
            home_address,
        };
        plan.validate().map_err(|e| refused(e.to_string()))?;
        Ok(plan)
    }
    pub(in crate::daemon) fn reconcile(&self, plan: &MovePlan) -> Result<bool> {
        if self.map != plan.map {
            return Err(refused("地址map改变，保留原计划，禁止重选目标"));
        }
        self.robot()?;
        let actual = self.barcode(&plan.barcode)?;
        if actual.is_cleaning() {
            return Err(refused("原条码现在被识别为清洗带"));
        }
        let destination = self.at(plan.destination.address)?;
        Self::enabled(destination, true)?;
        if Self::location(actual)? == plan.destination {
            if plan.source.address != plan.destination.address && self.at(plan.source.address)?.full
            {
                return Err(refused("目标已有原条码但原源位置被占用，需核对"));
            }
            return Ok(true);
        }
        if Self::location(actual)? != plan.source || destination.full {
            return Err(refused("原条码不在原源位置或原目标被占用，保留检查点核对"));
        }
        Self::enabled(actual, actual.element_type != ElementType::DataTransfer)?;
        Ok(false)
    }
}
