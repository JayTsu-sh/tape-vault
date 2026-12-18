//! INQUIRY 共用 helper：跨模块复用的标准 INQUIRY + VPD 解析 + sg 节点枚举。

use std::path::PathBuf;

use crate::error::Result;
use crate::scsi::cdb;
use crate::scsi::transport::ScsiTransport;

/// 规范化 FC 目标端口 WWPN；它与设备序列号一起标识换带器的预留域。
pub fn normalize_fc_target_port(value: &str) -> Result<String> {
    let hex = value.strip_prefix("0x").unwrap_or(value);
    if hex.len() != 16
        || !hex.bytes().all(|b| b.is_ascii_hexdigit())
        || hex.bytes().all(|b| b == b'0')
    {
        return Err(crate::error::TapeError::Ltfs(
            "changer_target_port 必须是非零的 16 位十六进制 FC WWPN".into(),
        ));
    }
    Ok(format!("0x{}", hex.to_ascii_lowercase()))
}

/// 从 Linux FC sysfs 读取 sg 节点实际连接的远端端口，不依赖 sgN/HCTL 顺序。
pub fn fc_target_port(path: &std::path::Path) -> Result<Option<String>> {
    fc_target_port_in(std::path::Path::new("/sys"), path)
}

fn fc_target_port_in(root: &std::path::Path, path: &std::path::Path) -> Result<Option<String>> {
    if !is_sg_node(path) {
        return Err(crate::error::TapeError::Ltfs("无效 sg 设备路径".into()));
    }
    let device = root
        .join("class/scsi_generic")
        .join(path.file_name().unwrap())
        .join("device");
    let device = std::fs::canonicalize(device)?;
    fc_target_port_for_device(root, &device)
}

/// 按已解析的 sysfs 设备路径找到 FC 目标端口。
pub(crate) fn fc_target_port_for_device(
    root: &std::path::Path,
    device: &std::path::Path,
) -> Result<Option<String>> {
    let Some(remote) = device
        .ancestors()
        .filter_map(|p| p.file_name())
        .find(|name| name.to_str().is_some_and(|name| name.starts_with("rport-")))
    else {
        return Ok(None);
    };
    let value = std::fs::read_to_string(
        root.join("class/fc_remote_ports")
            .join(remote)
            .join("port_name"),
    )?;
    normalize_fc_target_port(value.trim()).map(Some)
}

/// 标准 INQUIRY 返回的基础字段。
#[derive(Debug, Clone)]
pub struct InquiryStandard {
    pub peripheral_type: u8,
    pub vendor: String,
    pub product: String,
    pub revision: String,
}

impl InquiryStandard {
    pub(crate) fn require_changer_inventory(&self) -> Result<()> {
        if self.peripheral_type != 0x08 || self.vendor.is_empty() || self.product.is_empty() {
            return Err(crate::error::TapeError::Refused {
                reason: "机械手库存需要有效的标准 INQUIRY 外设类型、厂商及型号".into(),
            });
        }
        Ok(())
    }
}

/// 跑标准 INQUIRY (96 字节)，解析 peripheral type + vendor/product/revision。
pub fn standard_inquiry(dev: &dyn ScsiTransport) -> Result<InquiryStandard> {
    let cdb_bytes = cdb::inquiry(96);
    let mut buf = [0u8; 96];
    let result = dev.execute_read(&cdb_bytes, &mut buf, 10_000)?;
    if result.transferred < 36 || result.transferred > buf.len() {
        return Err(crate::error::TapeError::InvalidResponse {
            expected: 36,
            actual: result.transferred,
        });
    }
    let declared = 5 + usize::from(buf[4]);
    if declared < 36 || result.transferred < declared.min(buf.len()) {
        return Err(crate::error::TapeError::InvalidResponse {
            expected: declared.max(36).min(buf.len()),
            actual: result.transferred,
        });
    }
    if buf[0] & 0xe0 != 0 || !buf[8..36].iter().all(|b| (0x20..=0x7e).contains(b)) {
        return Err(crate::error::TapeError::Refused {
            reason: "标准 INQUIRY 的设备限定符或描述字段无效".into(),
        });
    }
    Ok(InquiryStandard {
        peripheral_type: buf[0] & 0x1F,
        vendor: String::from_utf8_lossy(&buf[8..16]).trim().to_string(),
        product: String::from_utf8_lossy(&buf[16..32]).trim().to_string(),
        revision: String::from_utf8_lossy(&buf[32..36]).trim().to_string(),
    })
}

/// 枚举 `/dev/sg*` 节点，按 sgN 的数字 N 升序排（避免 sg10 排在 sg2 前面的字典序问题）。
pub fn enumerate_sg_nodes() -> Result<Vec<PathBuf>> {
    let mut nodes = Vec::new();
    for entry in std::fs::read_dir("/dev")? {
        let path = entry?.path();
        if is_sg_node(&path) {
            nodes.push(path);
        }
    }
    nodes.sort_by_key(|p| sg_index(p).unwrap_or(u32::MAX));
    Ok(nodes)
}

fn is_sg_node(p: &std::path::Path) -> bool {
    p.file_name()
        .and_then(|s| s.to_str())
        .map(|n| n.starts_with("sg") && n.len() > 2 && n[2..].chars().all(|c| c.is_ascii_digit()))
        .unwrap_or(false)
}

fn sg_index(p: &std::path::Path) -> Option<u32> {
    p.file_name()
        .and_then(|s| s.to_str())
        .and_then(|n| n[2..].parse().ok())
}

/// Linux's cached VPD page 0x80, read without opening the device node.
pub(crate) fn sysfs_device_unit_serial(device: &std::path::Path) -> Option<String> {
    let bytes = std::fs::read(device.join("vpd_pg80")).ok()?;
    parse_unit_serial(&bytes)
}

fn parse_unit_serial(bytes: &[u8]) -> Option<String> {
    let [_, 0x80, hi, lo] = bytes.get(..4)? else {
        return None;
    };
    let len = usize::from(u16::from_be_bytes([*hi, *lo]));
    let value = std::str::from_utf8(bytes.get(4..4 + len)?)
        .ok()?
        .trim_matches(['\0', ' ']);
    (!value.is_empty() && value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)))
        .then(|| value.to_owned())
}

/// 读 VPD page 0x80 (Unit Serial Number)，返回 trim 后的非空字符串；失败或为空返回 None。
pub fn read_unit_serial(dev: &dyn ScsiTransport) -> Option<String> {
    read_unit_serial_checked(dev).ok()
}

pub(crate) fn read_unit_serial_checked(dev: &dyn ScsiTransport) -> Result<String> {
    let cdb_bytes = cdb::inquiry_vpd(0x80, 252);
    let mut buf = [0u8; 252];
    let result = dev.execute_read(&cdb_bytes, &mut buf, 10_000)?;
    buf.get(..result.transferred)
        .and_then(parse_unit_serial)
        .ok_or_else(|| crate::error::TapeError::Refused {
            reason: "缺少有效 VPD 0x80 序列号".into(),
        })
}

#[cfg(test)]
mod fc_port_tests {
    use super::*;

    #[test]
    fn cached_vpd_requires_the_complete_serial_page() {
        assert_eq!(
            parse_unit_serial(b"\x01\x80\0\x06DRIVE ").as_deref(),
            Some("DRIVE")
        );
        assert_eq!(parse_unit_serial(b"\x01\x80\0\x06DRIVE"), None);
        assert_eq!(parse_unit_serial(b"\x01\x83\0\x05DRIVE"), None);
        assert_eq!(parse_unit_serial(b"\x01\x80\0\x07DRIVE\xc2\xa0"), None);
    }

    #[test]
    fn standard_inquiry_checks_transferred_declared_size_and_descriptor_bytes() {
        struct Reply {
            transferred: usize,
            additional: u8,
            invalid_text: bool,
        }
        impl ScsiTransport for Reply {
            fn identity(&self) -> &str {
                "inquiry-fixture"
            }
            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<crate::scsi::device::ScsiResult> {
                unreachable!()
            }
            fn execute_write(
                &self,
                _: &[u8],
                _: &[u8],
                _: u32,
            ) -> Result<crate::scsi::device::ScsiResult> {
                unreachable!()
            }
            fn execute_read(
                &self,
                _: &[u8],
                out: &mut [u8],
                _: u32,
            ) -> Result<crate::scsi::device::ScsiResult> {
                out.fill(0);
                out[0] = 8;
                out[4] = self.additional;
                out[8..16].copy_from_slice(b"IBM     ");
                out[16..32].copy_from_slice(b"3573-TL         ");
                out[32..36].copy_from_slice(b"0001");
                if self.invalid_text {
                    out[8] = 0;
                }
                Ok(crate::scsi::device::ScsiResult {
                    status: 0,
                    sense: crate::scsi::sense::SenseInfo::from_bytes(&[]),
                    transferred: self.transferred,
                    duration_ms: 0,
                })
            }
        }
        for transferred in [0, 4, 5, 31, 35, 36, 95, 96, 97] {
            for additional in [0, 30, 31, 91, 255] {
                let expected = transferred <= 96
                    && additional >= 31
                    && transferred >= (usize::from(additional) + 5).min(96);
                let result = standard_inquiry(&Reply {
                    transferred,
                    additional,
                    invalid_text: false,
                });
                assert_eq!(
                    result.is_ok(),
                    expected,
                    "transferred={transferred}, additional={additional}"
                );
                if let Ok(value) = result {
                    assert_eq!(value.product, "3573-TL");
                    assert_eq!(value.peripheral_type, 8);
                }
            }
        }
        assert!(
            standard_inquiry(&Reply {
                transferred: 96,
                additional: 91,
                invalid_text: true
            })
            .is_err()
        );
    }

    #[test]
    fn fc_wwpn_requires_a_nonzero_exact_identifier() {
        assert_eq!(
            normalize_fc_target_port("5000E1117018605D").unwrap(),
            "0x5000e1117018605d"
        );
        assert_eq!(
            normalize_fc_target_port("0x5000e11170186070").unwrap(),
            "0x5000e11170186070"
        );
        for value in [
            "",
            "0000000000000000",
            "0x0",
            "5000e1117018607g",
            " 5000e11170186070",
            "5000e111701860700",
            "../../5000e11170",
        ] {
            assert!(normalize_fc_target_port(value).is_err(), "{value}");
        }
    }

    #[test]
    fn fc_sysfs_identity_is_independent_of_local_sg_order() {
        let root = std::env::temp_dir().join(format!("fc-sysfs-{}", uuid::Uuid::new_v4()));
        for (sg, remote, port) in [
            ("sg5", "rport-15:0-10", "0x5000e1117018605d"),
            ("sg7", "rport-15:0-11", "0x5000e11170186070"),
        ] {
            let device = root
                .join("devices/host15")
                .join(remote)
                .join("target15:0:1/15:0:1:1");
            std::fs::create_dir_all(&device).unwrap();
            let link = root.join("class/scsi_generic").join(sg);
            std::fs::create_dir_all(&link).unwrap();
            std::os::unix::fs::symlink(&device, link.join("device")).unwrap();
            let remote = root.join("class/fc_remote_ports").join(remote);
            std::fs::create_dir_all(&remote).unwrap();
            std::fs::write(remote.join("port_name"), format!("{port}\n")).unwrap();
            assert_eq!(
                fc_target_port_in(&root, std::path::Path::new(sg))
                    .unwrap()
                    .as_deref(),
                Some(port)
            );
        }
        let a = root.join("class/scsi_generic/sg5/device");
        let b = root.join("class/scsi_generic/sg7/device");
        let target_a = std::fs::read_link(&a).unwrap();
        let target_b = std::fs::read_link(&b).unwrap();
        std::fs::remove_file(&a).unwrap();
        std::fs::remove_file(&b).unwrap();
        std::os::unix::fs::symlink(target_b, &a).unwrap();
        std::os::unix::fs::symlink(target_a, &b).unwrap();
        assert_eq!(
            fc_target_port_in(&root, std::path::Path::new("sg5"))
                .unwrap()
                .as_deref(),
            Some("0x5000e11170186070")
        );
        assert_eq!(
            fc_target_port_in(&root, std::path::Path::new("sg7"))
                .unwrap()
                .as_deref(),
            Some("0x5000e1117018605d")
        );
        std::fs::remove_file(root.join("class/fc_remote_ports/rport-15:0-10/port_name")).unwrap();
        assert!(fc_target_port_in(&root, std::path::Path::new("sg7")).is_err());
        assert!(fc_target_port_in(&root, std::path::Path::new("sg0")).is_err());
        assert!(fc_target_port_in(&root, std::path::Path::new("../bad")).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
