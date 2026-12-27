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
    pub(crate) const MAX_SHARED_IE_SLOTS: usize = 256;

    pub(crate) fn validate_ranges(&self) -> Result<(), &'static str> {
        let mut ranges = [
            (self.transport_start, self.transport_count),
            (self.storage_start, self.storage_count),
            (self.ie_start, self.ie_count),
            (self.dt_start, self.dt_count),
        ];
        ranges.sort_unstable();
        let mut end = 0;
        for (start, count) in ranges {
            if count == 0 {
                continue;
            }
            let start = u32::from(start);
            let next = start + u32::from(count);
            if next > u32::from(u16::MAX) + 1 {
                return Err("搬带地址map超过16位地址空间");
            }
            if start < end {
                return Err("搬带地址map元素空间重叠");
            }
            end = next;
        }
        Ok(())
    }

    pub(crate) fn contains(&self, kind: ElementType, address: u16) -> bool {
        let (start, count) = match kind {
            ElementType::Transport => (self.transport_start, self.transport_count),
            ElementType::Storage => (self.storage_start, self.storage_count),
            ElementType::ImportExport => (self.ie_start, self.ie_count),
            ElementType::DataTransfer => (self.dt_start, self.dt_count),
        };
        address
            .checked_sub(start)
            .is_some_and(|offset| offset < count)
    }

    pub(crate) fn resource_count(&self) -> usize {
        usize::from(self.storage_count) + usize::from(self.ie_count) + usize::from(self.dt_count)
    }

    pub(crate) fn shared_ie_addresses(
        &self,
    ) -> Result<std::collections::BTreeSet<u16>, &'static str> {
        if usize::from(self.ie_count) > Self::MAX_SHARED_IE_SLOTS {
            return Err("共享 I/E 每个物理库最多支持 256 个槽，无法登记完整布局");
        }
        self.validate_ranges()
            .map_err(|_| "共享 I/E 地址范围无效")?;
        (0..self.ie_count)
            .map(|offset| {
                self.ie_start
                    .checked_add(offset)
                    .ok_or("共享 I/E 地址范围无效")
            })
            .collect()
    }
}

/// DTE 的 DVCID 扩展，保留编码、标识类型和完整原始标识。
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct DriveIdentifier {
    pub code_set: u8,
    pub identifier_type: u8,
    pub raw: Vec<u8>,
}

impl DriveIdentifier {
    pub(crate) fn t10_model(&self) -> Option<(&str, &str)> {
        self.serial()?;
        if self.identifier_type != 1 {
            return None;
        }
        let raw = std::str::from_utf8(&self.raw).ok()?;
        Some((raw.get(..8)?.trim(), raw.get(8..24)?.trim()))
    }

    fn serial(&self) -> Option<&str> {
        if !matches!(self.code_set, 2 | 3) {
            return None;
        }
        let raw = std::str::from_utf8(&self.raw).ok()?;
        let serial = match self.identifier_type {
            // 设备定义的 VTL 标识直接返回完整序列号。
            0 => raw,
            // IBM SC27-4641 的 DTE T10 ID 是 8 字节厂商、16 字节型号及序列号。
            1 if raw.get(..8) == Some("IBM     ") => {
                let product = raw.get(8..24)?.trim_end_matches(' ');
                if product.is_empty() || !product.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
                    return None;
                }
                raw.get(24..)?
            }
            _ => return None,
        }
        .trim_matches(['\0', ' ']);
        (!serial.is_empty() && serial.bytes().all(|b| (0x20..=0x7e).contains(&b))).then_some(serial)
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
    /// DVCID 的原始文本展示值。
    pub drive_id: Option<String>,
    pub drive_identifier: Option<DriveIdentifier>,
}

impl ElementStatus {
    pub(crate) fn confirmed_empty(&self) -> bool {
        !self.full && !self.exception && !self.disabled
    }
    /// 提取可核验的完整 VPD 0x80 序列号。
    pub fn drive_serial(&self) -> Option<&str> {
        (self.element_type == ElementType::DataTransfer)
            .then(|| self.drive_identifier.as_ref()?.serial())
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
    fn dvcid_serial_uses_the_complete_identifier_or_ibm_serial_field() {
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
            drive_identifier: None,
        };
        for (identifier_type, raw, expected) in [
            (0, "", None),
            (0, "   ", None),
            (0, "117018605B", Some("117018605B")),
            (0, "RACK 001", Some("RACK 001")),
            (
                1,
                "IBM     ULT3580-TD8     117018605B  ",
                Some("117018605B"),
            ),
            (1, "IBM ULT3580-TD8 117018605B", None),
            (3, "117018605B", None),
        ] {
            row.drive_identifier = Some(DriveIdentifier {
                code_set: 2,
                identifier_type,
                raw: raw.as_bytes().into(),
            });
            assert_eq!(row.drive_serial(), expected);
        }
        row.element_type = ElementType::Storage;
        assert_eq!(row.drive_serial(), None);
    }
}
