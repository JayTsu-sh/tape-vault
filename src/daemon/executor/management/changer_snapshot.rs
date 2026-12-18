//! Planning and reconciliation against one complete changer sample.
use crate::changer::element::{ElementAddressMap, ElementStatus, ElementType};
use crate::error::{Result, TapeError};
use crate::managed_catalog::{ManagementRequest, MoveLocation, MoveLocationKind, MovePlan};
use serde_json::Value;
use std::collections::BTreeMap;

fn refused(reason: impl Into<String>) -> TapeError {
    TapeError::Refused {
        reason: reason.into(),
    }
}

pub(in crate::daemon) struct Snapshot {
    pub(in crate::daemon) map: ElementAddressMap,
    pub(in crate::daemon) rows: Vec<ElementStatus>,
    pub(in crate::daemon) observation: Value,
    pub(in crate::daemon) element_placements: Option<ElementPlacementSample>,
}

pub(in crate::daemon) struct ElementPlacementSample {
    pub(in crate::daemon) inventory_revision: [u8; 24],
    pub(in crate::daemon) slots: BTreeMap<u16, [u8; 24]>,
}
impl Snapshot {
    pub(in crate::daemon) fn at(&self, address: u16) -> Result<&ElementStatus> {
        self.rows
            .iter()
            .find(|e| e.address == address)
            .ok_or_else(|| refused(format!("完整库存缺少元素 {address:#06x}")))
    }
    pub(in crate::daemon) fn barcode(&self, barcode: &str) -> Result<&ElementStatus> {
        let mut locations = self
            .rows
            .iter()
            .filter(|e| e.full && e.volume_tag.as_deref() == Some(barcode));
        let source = locations
            .next()
            .ok_or_else(|| refused(format!("完整库存中未找到条码 {barcode}")))?;
        if locations.next().is_some() {
            return Err(refused(format!(
                "物理带库中条码 {barcode} 重复，需核对实物"
            )));
        }
        Ok(source)
    }
    pub(in crate::daemon) fn confirmed_empty(row: &ElementStatus) -> bool {
        !row.full && !row.exception && !row.disabled
    }

    pub(in crate::daemon) fn storage_unavailable(&self, address: u16) -> bool {
        self.at(address).is_ok_and(|row| {
            row.element_type == ElementType::Storage
                && (row.full || Self::enabled(row, true).is_err())
        })
    }

    pub(in crate::daemon) fn drive_mount_ended(&self, address: u16, barcode: &str) -> bool {
        self.at(address).is_ok_and(|source| {
            source.element_type == ElementType::DataTransfer
                && !source.exception
                && !source.disabled
                && (!source.full
                    || source
                        .volume_tag
                        .as_deref()
                        .is_some_and(|tag| tag != barcode))
        }) || self
            .barcode(barcode)
            .is_ok_and(|medium| medium.address != address)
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
        shared_ie_addresses: &[u16],
    ) -> Result<MovePlan> {
        self.robot()?;
        let barcode = request.value()["change"]["barcode"]
            .as_str()
            .expect("barcode");
        let source = self.barcode(barcode)?;
        if request.value()["change"]["destination"] == "ieslot"
            && source.element_type == ElementType::DataTransfer
        {
            return Err(refused(crate::library::DRIVE_EXPORT_REQUIRES_HOME));
        }
        if source.is_cleaning() {
            return Err(refused("清洗带不支持运维搬带"));
        }
        Self::require_data_medium(source)?;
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
            Some("ieslot") if source.element_type == ElementType::ImportExport => {
                return Err(refused("介质已在 I/E 槽，请核对原出库任务"));
            }
            Some("ieslot") => self
                .rows
                .iter()
                .filter(|e| e.element_type == ElementType::ImportExport && !e.full)
                .filter(|e| !shared_ie_addresses.contains(&e.address))
                .filter(|e| Self::enabled(e, true).is_ok())
                .filter(|e| e.export_enabled == Some(true))
                .filter(|e| resources.is_none_or(|r| r.ie_slots.contains(&e.address)))
                .min_by_key(|e| e.address)
                .ok_or_else(|| refused("请求范围内没有可访问且允许出库的空 I/E 槽"))?,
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
        if plan.source != plan.destination {
            self.require_move_capabilities(&plan)?;
        }
        Ok(plan)
    }

    fn require_data_medium(element: &ElementStatus) -> Result<()> {
        if !element.is_data_medium() {
            return Err(refused("介质类型待核对，须由设备确认是数据带"));
        }
        Ok(())
    }

    pub(in crate::daemon) fn require_move_capabilities(&self, plan: &MovePlan) -> Result<()> {
        let source = self.at(plan.source.address)?;
        Self::require_data_medium(source)?;
        if source.operator_inserted == Some(true) {
            return Err(refused("I/E 介质由人工放入，须走显式入库流程"));
        }
        if plan.source.kind == MoveLocationKind::ImportExport && source.import_enabled != Some(true)
        {
            return Err(refused("原 I/E 槽未确认允许入库"));
        }
        if plan.destination.kind == MoveLocationKind::ImportExport
            && self.at(plan.destination.address)?.export_enabled != Some(true)
        {
            return Err(refused("原 I/E 槽未确认允许出库"));
        }
        Ok(())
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
            if actual.operator_inserted == Some(true) {
                return Err(refused("原目标 I/E 槽内有人工放入的介质，须核对原交接"));
            }
            if plan.source.address != plan.destination.address {
                let source = self.at(plan.source.address)?;
                if Self::location(source)? != plan.source || !Self::confirmed_empty(source) {
                    return Err(refused("目标已有原条码但无法确认原源位置为空，需核对"));
                }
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

#[cfg(test)]
pub(in crate::daemon) fn test_inventory() -> (ElementAddressMap, Vec<ElementStatus>) {
    use ElementType::*;
    let map = ElementAddressMap {
        transport_start: 0,
        transport_count: 1,
        storage_start: 1001,
        storage_count: 2,
        ie_start: 101,
        ie_count: 2,
        dt_start: 1,
        dt_count: 2,
    };
    let rows = [
        (Transport, 0),
        (Storage, 1001),
        (Storage, 1002),
        (ImportExport, 101),
        (ImportExport, 102),
        (DataTransfer, 1),
        (DataTransfer, 2),
    ]
    .into_iter()
    .map(|(element_type, address)| {
        let full = address == map.storage_start;
        ElementStatus {
            address,
            element_type,
            full,
            accessible: Some(true),
            import_enabled: Some(true),
            export_enabled: Some(true),
            operator_inserted: Some(false),
            exception: false,
            asc: 0,
            ascq: 0,
            disabled: false,
            medium_type: Some(1),
            volume_tag: full.then(|| "TEST01L8".into()),
            source_address: None,
            drive_id: (element_type == DataTransfer)
                .then(|| format!("SIMDRV{:04}", address - map.dt_start)),
        }
    })
    .collect();
    (map, rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use uuid::Uuid;

    #[test]
    fn drive_mount_ends_on_positive_evidence_even_without_a_new_location() {
        let (map, rows) = test_inventory();
        let address = map.dt_start;
        let mut snapshot = Snapshot {
            element_placements: None,
            map,
            rows,
            observation: Value::Null,
        };
        let slot = snapshot
            .rows
            .iter()
            .position(|e| e.address == address)
            .unwrap();
        let ended = |snapshot: &Snapshot| snapshot.drive_mount_ended(address, "MOUNT1L8");
        assert!(ended(&snapshot));
        snapshot.rows[slot].exception = true;
        assert!(!ended(&snapshot));
        snapshot.rows[slot].exception = false;
        snapshot.rows[slot].full = true;
        assert!(!ended(&snapshot));
        snapshot.rows[slot].volume_tag = Some("MOUNT1L8".into());
        assert!(!ended(&snapshot));
        snapshot.rows[slot].volume_tag = Some("OTHER1L8".into());
        assert!(ended(&snapshot));
    }

    #[test]
    fn drive_arrival_requires_a_trustworthy_empty_source() {
        let (map, rows) = test_inventory();
        let mut snapshot = Snapshot {
            element_placements: None,
            map,
            rows,
            observation: Value::Null,
        };
        let slot = snapshot
            .rows
            .iter()
            .position(|e| e.address == snapshot.map.dt_start)
            .unwrap();
        let plan = MovePlan {
            version: 1,
            barcode: "TEST01L8".into(),
            captured_at: crate::ltfs::label::ltfs_time_now(),
            map: snapshot.map.clone(),
            source: Snapshot::location(&snapshot.rows[slot]).unwrap(),
            destination: Snapshot::location(snapshot.barcode("TEST01L8").unwrap()).unwrap(),
            home_address: Some(snapshot.map.storage_start),
        };
        for (exception, disabled) in [(true, false), (false, true)] {
            snapshot.rows[slot].exception = exception;
            snapshot.rows[slot].disabled = disabled;
            assert!(snapshot.reconcile(&plan).is_err());
        }
        snapshot.rows[slot].disabled = false;
        assert!(snapshot.reconcile(&plan).unwrap());
        snapshot.rows[slot].drive_id = Some("OTHERDRV01".into());
        assert!(snapshot.reconcile(&plan).is_err());
    }

    #[test]
    fn move_planning_rejects_duplicate_media_and_unproven_ie_directions() {
        let (map, rows) = test_inventory();
        let mut snapshot = Snapshot {
            element_placements: None,
            map,
            rows,
            observation: json!({"observed_at":crate::ltfs::label::ltfs_time_now()}),
        };
        let request = ManagementRequest::parse(json!({"version":1,"library":"SIMLIB",
            "namespace":Uuid::new_v4(),"epoch":1,"operation":Uuid::new_v4(),"change":{
                "kind":"media-move","barcode":"TEST01L8","destination":"ieslot", "pool":null,
                "volume":null,"revision":null}}))
        .unwrap();
        let plan = snapshot.plan(&request, None, None, &[]).unwrap();
        let other_ie = plan.destination.address + 1;
        let other = snapshot
            .plan(&request, None, None, &[plan.destination.address])
            .unwrap();
        assert_eq!(other.destination.address, other_ie);
        let mut duplicate = snapshot.at(plan.source.address).unwrap().clone();
        duplicate.address += 1;
        snapshot.rows.push(duplicate);
        assert!(
            snapshot
                .plan(&request, None, None, &[])
                .unwrap_err()
                .to_string()
                .contains("重复")
        );
        snapshot.rows.pop();

        let ie = snapshot
            .rows
            .iter_mut()
            .find(|row| row.address == plan.destination.address)
            .unwrap();
        ie.export_enabled = Some(false);
        assert!(
            snapshot
                .plan(&request, None, None, &[other_ie])
                .unwrap_err()
                .to_string()
                .contains("允许出库")
        );
        assert!(snapshot.require_move_capabilities(&plan).is_err());

        for row in &mut snapshot.rows {
            if row.address == plan.source.address {
                row.full = false;
                row.volume_tag = None;
            }
            if row.address == plan.destination.address {
                row.full = true;
                row.volume_tag = Some("TEST01L8".into());
                row.source_address = Some(plan.source.address);
                row.export_enabled = Some(true);
            }
        }
        let mut return_request = request.value().clone();
        return_request["change"]["destination"] = json!("homeslot");
        let return_request = ManagementRequest::parse(return_request).unwrap();
        assert!(
            snapshot
                .plan(&return_request, Some(&plan), None, &[])
                .is_ok()
        );
        let ie = snapshot
            .rows
            .iter_mut()
            .find(|row| row.address == plan.destination.address)
            .unwrap();
        ie.operator_inserted = Some(true);
        assert!(
            snapshot
                .plan(&return_request, Some(&plan), None, &[])
                .unwrap_err()
                .to_string()
                .contains("人工放入")
        );
        assert!(snapshot.reconcile(&plan).is_err());
    }
}
