//! 换带器 Element 类型定义

/// Element 类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElementType {
    /// 机械臂（Transport）
    Transport = 1,
    /// 存储槽位（Storage Slot）
    Storage = 2,
    /// 邮槽（Import/Export）
    ImportExport = 3,
    /// 数据传输（Tape Drive）
    DataTransfer = 4,
}

impl ElementType {
    pub fn from_u8(val: u8) -> Option<Self> {
        match val {
            1 => Some(Self::Transport),
            2 => Some(Self::Storage),
            3 => Some(Self::ImportExport),
            4 => Some(Self::DataTransfer),
            _ => None,
        }
    }
}

/// Element 地址映射（通过 MODE SENSE page 0x1D 获取）
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElementAddressMap {
    pub transport_start: u16,
    pub transport_count: u16,
    pub storage_start: u16,
    pub storage_count: u16,
    pub ie_start: u16,
    pub ie_count: u16,
    pub dt_start: u16,
    pub dt_count: u16,
}

impl ElementAddressMap {
    pub(crate) fn shared_ie_addresses(&self) -> Option<std::collections::BTreeSet<u16>> {
        if self.ie_count > 256 {
            return None;
        }
        (0..self.ie_count)
            .map(|offset| self.ie_start.checked_add(offset))
            .collect()
    }
}

/// 单个 Element 的状态
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ElementStatus {
    /// Element 地址
    pub address: u16,
    /// Element 类型
    pub element_type: ElementType,
    /// 是否有介质
    pub full: bool,
    /// Access 位；机械手 descriptor 没有该字段。
    pub accessible: Option<bool>,
    /// InEnab 和 ExEnab 只存在于 I/E 元素描述符。
    pub import_enabled: Option<bool>,
    pub export_enabled: Option<bool>,
    /// I/E 描述符的 ImpExp 位，表示介质由操作员放入。
    pub operator_inserted: Option<bool>,
    /// Except 位；异常细节保留原始 ASC/ASCQ。
    pub exception: bool,
    pub asc: u8,
    pub ascq: u8,
    /// ED 位：元素被禁用。
    pub disabled: bool,
    /// READ ELEMENT STATUS descriptor byte 9 bits 2..0；0 表示设备未指定。
    pub medium_type: Option<u8>,
    /// Volume Tag（磁带条码）
    pub volume_tag: Option<String>,
    /// 源 element 地址（如果介质被移入）
    pub source_address: Option<u16>,
    /// DTE 元素返回的 device identifier（DVCID 位启用时），通常是驱动器序列号。
    pub drive_id: Option<String>,
}

impl ElementStatus {
    /// DVCID may contain fixed vendor/model fields before the VPD 0x80 serial.
    /// Compare the complete final token, never a substring of another serial.
    pub fn drive_serial(&self) -> Option<&str> {
        (self.element_type == ElementType::DataTransfer)
            .then(|| self.drive_id.as_deref()?.split_whitespace().last())
            .flatten()
    }

    pub fn cleaning_source(&self) -> Option<&'static str> {
        self.full
            .then(|| cleaning_source(self.medium_type, self.volume_tag.as_deref()))
            .flatten()
    }

    pub fn is_cleaning(&self) -> bool {
        self.cleaning_source().is_some()
    }

    pub(crate) fn is_data_medium(&self) -> bool {
        // TS4300 Element Status: 1 = data medium, 4 = WORM medium.
        self.full && matches!(self.medium_type, Some(1 | 4)) && !self.is_cleaning()
    }
}

/// IBM TS4300 SCSI Reference SC27-4641-00，READ ELEMENT STATUS：2=Cleaning。
/// 兼容未报告类型的设备/旧缓存；CLN 是清洗卷保留前缀，L1 后缀本身不是清洗标志。
pub fn cleaning_source(medium_type: Option<u8>, barcode: Option<&str>) -> Option<&'static str> {
    if medium_type == Some(2) {
        return Some("element_status");
    }
    let barcode = barcode?;
    let volser = if barcode.len() == 8 {
        barcode.strip_suffix("L1")?
    } else {
        barcode
    };
    (volser.len() == 6
        && volser.starts_with("CLN")
        && volser
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
    .then_some("barcode")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dvcid_serial_is_the_complete_last_token_of_a_drive() {
        let mut row = ElementStatus {
            address: 1,
            element_type: ElementType::DataTransfer,
            full: false,
            accessible: Some(true),
            import_enabled: None,
            export_enabled: None,
            operator_inserted: None,
            exception: false,
            asc: 0,
            ascq: 0,
            disabled: false,
            medium_type: None,
            volume_tag: None,
            source_address: None,
            drive_id: None,
        };
        for (id, expected) in [
            (None, None),
            (Some(""), None),
            (Some("   "), None),
            (Some("117018605B"), Some("117018605B")),
            (
                Some("IBM     ULT3580-TD8     117018605B  "),
                Some("117018605B"),
            ),
            (Some("IBM 117018605B 117018605BX"), Some("117018605BX")),
        ] {
            row.drive_id = id.map(str::to_owned);
            assert_eq!(row.drive_serial(), expected);
        }
        row.element_type = ElementType::Storage;
        assert_eq!(row.drive_serial(), None);
    }
}
