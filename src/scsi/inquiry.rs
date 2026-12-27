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

/// Binary, FC, target-port NAA designator used to bind the relative port.
pub(super) fn fc_target_naa(header: &[u8; 4], body: &[u8]) -> Option<u64> {
    let naa: [u8; 8] = body.try_into().ok()?;
    (header[..3] == [0x01, 0x93, 0] && naa[0] >> 4 == 5).then(|| u64::from_be_bytes(naa))
}

pub(crate) const FC_PORT_VPD_TIMEOUT_MS: u32 = 10_000;

#[cfg(feature = "fdb")]
fn read_fc_port_vpd(dev: &dyn ScsiTransport, page: u8, kind: u8) -> Result<Option<Vec<u8>>> {
    const ALLOCATION: u16 = 4096;
    let mut data = vec![0; usize::from(ALLOCATION)];
    let reply = match dev.execute_read(
        &cdb::inquiry_vpd(page, ALLOCATION),
        &mut data,
        FC_PORT_VPD_TIMEOUT_MS,
    ) {
        Ok(reply) => reply,
        Err(crate::error::TapeError::ScsiCommand {
            status: 2,
            sense_key: 5,
            asc: asc @ (0x20 | 0x24),
            ascq: 0,
            sense: Some(sense),
        }) if sense.current_condition() == Some((5, asc, 0)) => return Ok(None),
        Err(error) => return Err(error),
    };
    data.truncate(reply.good_transfer(data.len())?);
    let invalid = || crate::error::TapeError::NotReady(format!("FC VPD {page:#x} 页头或长度无效"));
    let (header, payload) = data.split_first_chunk::<4>().ok_or_else(invalid)?;
    if !matches!(kind, 1 | 8)
        || header[0] != kind
        || header[1] != page
        || usize::from(u16::from_be_bytes([header[2], header[3]])) != payload.len()
    {
        return Err(invalid());
    }
    Ok(Some(data))
}

#[cfg(feature = "fdb")]
fn fc_port_designators(mut data: &[u8]) -> Option<(Option<u64>, Option<u16>)> {
    let mut target = None;
    let mut relative = None;
    while !data.is_empty() {
        let (header, body) = data.split_first_chunk::<4>()?;
        let (value, rest) = body.split_at_checked(usize::from(header[3]))?;
        data = rest;
        if let Some(port) = fc_target_naa(header, value)
            && target.replace(port).is_some()
        {
            return None;
        }
        if header[..3] == [0x01, 0x94, 0] {
            let [0, 0, hi, lo] = value else { return None };
            let relative_id = u16::from_be_bytes([*hi, *lo]);
            if relative_id == 0 || relative.replace(relative_id).is_some() {
                return None;
            }
        }
    }
    Some((target, relative))
}

#[cfg(feature = "fdb")]
pub(super) fn read_fc_relative_target_port(
    dev: &dyn ScsiTransport,
    wwpn: u64,
) -> Result<Option<u16>> {
    read_fc_relative_port_for_type(dev, wwpn, standard_inquiry(dev)?.peripheral_type)
}

#[cfg(feature = "fdb")]
pub(super) fn read_fc_relative_port_for_type(
    dev: &dyn ScsiTransport,
    wwpn: u64,
    kind: u8,
) -> Result<Option<u16>> {
    let mut addressed_relative = None;
    if let Some(vpd) = read_fc_port_vpd(dev, 0x83, kind)? {
        let Some((port, relative)) = fc_port_designators(&vpd[4..]) else {
            return Ok(None);
        };
        if let Some(port) = port {
            if port != wwpn {
                return Ok(None);
            }
            if relative.is_some() {
                return Ok(relative);
            }
        }
        addressed_relative = relative;
    }
    // IBM changers can expose the WWPN-to-RTPI mapping only on the SCSI Ports page.
    let Some(relative) = port_map_for_type(dev, kind)?.and_then(|m| m.get(&wwpn).copied()) else {
        return Ok(None);
    };
    Ok(addressed_relative
        .is_none_or(|value| value == relative)
        .then_some(relative))
}

#[cfg(feature = "fdb")]
pub(super) fn read_fc_target_port_map(
    dev: &dyn ScsiTransport,
) -> Result<Option<std::collections::BTreeMap<u64, u16>>> {
    port_map_for_type(dev, standard_inquiry(dev)?.peripheral_type)
}
#[cfg(feature = "fdb")]
fn port_map_for_type(
    dev: &dyn ScsiTransport,
    kind: u8,
) -> Result<Option<std::collections::BTreeMap<u64, u16>>> {
    let Some(vpd) = read_fc_port_vpd(dev, 0x88, kind)? else {
        return Ok(None);
    };
    parse_fc_target_port_map(&vpd)
        .map(Some)
        .ok_or_else(|| crate::error::TapeError::NotReady("FC 端口映射无效".into()))
}
#[cfg(feature = "fdb")]
fn parse_fc_target_port_map(vpd: &[u8]) -> Option<std::collections::BTreeMap<u64, u16>> {
    let mut ports = &vpd[4..];
    let mut mapping = std::collections::BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    while !ports.is_empty() {
        let (descriptor, body) = ports.split_first_chunk::<8>()?;
        let relative = u16::from_be_bytes([descriptor[2], descriptor[3]]);
        if relative == 0 || !seen.insert(relative) {
            return None;
        }
        let transport_length = usize::from(u16::from_be_bytes([descriptor[6], descriptor[7]]));
        let (target_header, target_body) =
            body.get(transport_length..)?.split_first_chunk::<4>()?;
        let target_length = usize::from(u16::from_be_bytes([target_header[2], target_header[3]]));
        let (target, remaining) = target_body.split_at_checked(target_length)?;
        ports = remaining;
        let (port, named_relative) = fc_port_designators(target)?;
        if named_relative.is_some_and(|value| value != relative) {
            return None;
        }
        if let Some(port) = port
            && mapping.insert(port, relative).is_some()
        {
            return None;
        }
    }
    Some(mapping)
}

#[cfg(all(test, feature = "fdb"))]
#[test]
fn fc_relative_target_port_requires_a_unique_well_formed_wwpn_mapping() {
    use crate::scsi::device::ScsiResult;
    use crate::scsi::sense::SenseInfo;

    struct InquiryPages(Vec<u8>, Vec<u8>);
    impl ScsiTransport for InquiryPages {
        fn identity(&self) -> &str {
            "sim:FC INQUIRY"
        }

        fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }

        fn execute_read(&self, cdb: &[u8], buf: &mut [u8], _: u32) -> Result<ScsiResult> {
            let mut standard = vec![b' '; 36];
            standard[0] = 8;
            standard[4] = 31;
            let page = match cdb {
                [0x12, 0, ..] => &standard,
                [0x12, 1, 0x83, ..] => &self.0,
                [0x12, 1, 0x88, ..] => &self.1,
                _ => unreachable!(),
            };
            buf[..page.len()].copy_from_slice(page);
            Ok(ScsiResult {
                status: 0,
                sense: SenseInfo::from_bytes(&[]),
                transferred: page.len(),
                duration_ms: 0,
            })
        }

        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }
    }

    const PORT_1: u64 = 0x5000_e111_7018_605c;
    const PORT_2: u64 = 0x5000_e111_7018_605d;
    fn page(page_code: u8, payload: &[u8]) -> Vec<u8> {
        let mut data = vec![8, page_code];
        data.extend((payload.len() as u16).to_be_bytes());
        data.extend(payload);
        data
    }
    fn descriptor(relative: u16, wwpn: u64) -> Vec<u8> {
        let mut row = vec![0, 0];
        row.extend(relative.to_be_bytes());
        row.extend([0, 0, 0, 0, 0, 0, 0, 12, 0x01, 0x93, 0, 8]);
        row.extend(wwpn.to_be_bytes());
        row
    }
    let vpd83 = page(0x83, &[]);
    let ports = [descriptor(1, PORT_1), descriptor(2, PORT_2)].concat();
    assert_eq!(
        read_fc_relative_target_port(&InquiryPages(vpd83.clone(), page(0x88, &ports)), PORT_2)
            .unwrap(),
        Some(2)
    );
    let duplicate = [ports.clone(), descriptor(3, PORT_2)].concat();
    assert!(
        read_fc_relative_target_port(&InquiryPages(vpd83.clone(), page(0x88, &duplicate)), PORT_2)
            .is_err()
    );
    let mut truncated = page(0x88, &ports);
    truncated.pop();
    assert!(read_fc_relative_target_port(&InquiryPages(vpd83, truncated), PORT_2).is_err());

    // Scalar i3-i6 351G returns only a T10 identifier on page 83h and
    // advertises its WWPN-to-RTPI mapping on page 88h.
    let mut quantum_t10 = vec![0x02, 0x01, 0x00, 0x20];
    quantum_t10.extend(b"QUANTUM FQR2533001_LLA");
    quantum_t10.resize(4 + 32, b' ');
    let quantum_port = 0x5003_08c4_431f_5001;
    let quantum_ports = [descriptor(1, quantum_port), descriptor(2, quantum_port + 1)].concat();
    let quantum = InquiryPages(page(0x83, &quantum_t10), page(0x88, &quantum_ports));
    assert_eq!(
        read_fc_relative_target_port(&quantum, quantum_port).unwrap(),
        Some(1)
    );
    assert_eq!(
        parse_unit_serial(b"\x08\x80\x00\x18QUANTUMFQR2533001_LLA   ").as_deref(),
        Some("QUANTUMFQR2533001_LLA")
    );

    let mut addressed = vec![0x01, 0x93, 0, 8];
    addressed.extend(PORT_1.to_be_bytes());
    addressed.extend([0x01, 0x94, 0, 4, 0, 0, 0, 1]);
    let mut invalid_map = page(0x88, &ports);
    invalid_map[0] = 1;
    assert!(
        read_fc_relative_target_port(&InquiryPages(page(0x83, &[]), invalid_map), PORT_1).is_err()
    );
    let mut wrong = page(0x83, &addressed);
    wrong[0] = 1;
    assert!(
        read_fc_relative_target_port(&InquiryPages(wrong, page(0x88, &ports)), PORT_1).is_err()
    );
    let device = InquiryPages(page(0x83, &addressed), page(0x88, &ports));
    assert_eq!(
        read_fc_relative_target_port(&device, PORT_1).unwrap(),
        Some(1)
    );
    assert_eq!(read_fc_relative_target_port(&device, PORT_2).unwrap(), None);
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
    let transferred = result.good_transfer(buf.len())?;
    if transferred < 36 {
        return Err(crate::error::TapeError::InvalidResponse {
            expected: 36,
            actual: transferred,
        });
    }
    let declared = 5 + usize::from(buf[4]);
    if declared < 36 || transferred < declared.min(buf.len()) {
        return Err(crate::error::TapeError::InvalidResponse {
            expected: declared.max(36).min(buf.len()),
            actual: transferred,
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

pub(crate) fn is_sg_node(p: &std::path::Path) -> bool {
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
    let [0..=0x1f, 0x80, hi, lo] = bytes.get(..4)? else {
        return None;
    };
    let len = usize::from(u16::from_be_bytes([*hi, *lo]));
    if bytes.len() != 4 + len {
        return None;
    }
    let value = std::str::from_utf8(bytes.get(4..4 + len)?)
        .ok()?
        .trim_matches(['\0', ' ']);
    (!value.is_empty() && value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)))
        .then(|| value.to_owned())
}

/// 读 VPD page 0x80 (Unit Serial Number)，返回 trim 后的非空字符串；失败或为空返回 None。
pub fn read_unit_serial(dev: &dyn ScsiTransport) -> Option<String> {
    let standard = standard_inquiry(dev).ok()?;
    read_unit_serial_checked(dev, standard.peripheral_type).ok()
}

pub(crate) fn read_unit_serial_checked(
    dev: &dyn ScsiTransport,
    expected_type: u8,
) -> Result<String> {
    let cdb_bytes = cdb::inquiry_vpd(0x80, 252);
    let mut buf = [0u8; 252];
    let result = dev.execute_read(&cdb_bytes, &mut buf, 10_000)?;
    buf.get(..result.good_transfer(buf.len())?)
        .filter(|page| page.first() == Some(&expected_type))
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
        assert_eq!(parse_unit_serial(b"\x08\x80\0\x04MAINXYZ"), None);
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

#[cfg(test)]
#[test]
fn failed_identity_response_cannot_identify_device() {
    use crate::scsi::{device::ScsiResult, sense::SenseInfo};
    struct InquiryPages(Vec<u8>, Vec<u8>);
    impl ScsiTransport for InquiryPages {
        fn identity(&self) -> &str {
            "sim:FC INQUIRY"
        }

        fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }

        fn execute_read(&self, cdb: &[u8], buf: &mut [u8], _: u32) -> Result<ScsiResult> {
            let page = match cdb {
                [0x12, 1, 0x80, ..] => &self.0,
                [0x12, 0, 0, ..] => &self.1,
                _ => unreachable!(),
            };
            buf[..page.len()].copy_from_slice(page);
            Ok(ScsiResult {
                status: 2,
                sense: SenseInfo::from_bytes(&[0x70, 0, 0]),
                transferred: page.len(),
                duration_ms: 0,
            })
        }

        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }
    }

    let mut standard = vec![b' '; 36];
    standard[0] = 8;
    standard[4] = 31;
    standard[8..11].copy_from_slice(b"IBM");
    standard[16..20].copy_from_slice(b"TAPE");
    let dev = InquiryPages(vec![8, 0x80, 0, 2, b'D', b'1'], standard);
    assert!(read_unit_serial_checked(&dev, 8).is_err());
    assert!(standard_inquiry(&dev).is_err());
}
