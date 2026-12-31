//! Periodic capability check only. No handle or cached result escapes to I/O,
//! reservation, discovery or takeover. Each success needs a live FC response.
use super::*;
use crate::scsi::{cdb, inquiry::FC_PORT_VPD_TIMEOUT_MS};

const MODEL: &[u8; 24] = b"IBM     ULT3580-TD8     ";
const REVISION: &str = "KAH0";

fn is_td8(vendor: &str, product: &str) -> bool {
    vendor == "IBM" && product == "ULT3580-TD8"
}

struct Binding {
    initiator: u64,
    page: [u8; 74],
}

fn invalid() -> TapeError {
    TapeError::NotReady("TD8 后台探测的设备身份或 FC 路径不一致".into())
}

// IBM GA32-0928-08, tables 205–209. Only the observed four-descriptor
// layout qualifies. The T10 identifier includes both model and unit serial.
fn matches_page(page: &[u8; 74], serial: &str, target: u64) -> bool {
    page[..8] == [1, 0x83, 0, 70, 2, 1, 0, 34]
        && &page[8..32] == MODEL
        && &page[32..42] == serial.as_bytes()
        && page[42..46] == [1, 3, 0, 8]
        && page[46] >> 4 == 5
        && page[54..60] == [1, 0x94, 0, 4, 0, 0]
        && matches!(page[60..62], [0, 1 | 2])
        && page[62..66] == [1, 0x93, 0, 8]
        && page[66] >> 4 == 5
        && page[66..] == target.to_be_bytes()
}

// On the first live observation the kernel may have cached an older
// layout. Only recognise a reordering or extension with all four original
// designators intact. This can request a full open, never create a binding.
fn alternate_layout(page: &[u8], serial: &str, target: u64) -> bool {
    let Some((header, mut body)) = page.split_first_chunk::<4>() else {
        return false;
    };
    if header[..2] != [1, 0x83]
        || usize::from(u16::from_be_bytes([header[2], header[3]])) != body.len()
    {
        return false;
    }
    let mut known = [0u8; 74];
    known[..4].copy_from_slice(&[1, 0x83, 0, 70]);
    while !body.is_empty() {
        let Some(h) = body.first_chunk::<4>() else {
            return false;
        };
        let Some((entry, rest)) = body.split_at_checked(4 + usize::from(h[3])) else {
            return false;
        };
        body = rest;
        if h[3] == 0 {
            return false;
        }
        let slot = match h[1] & 0x3f {
            0x01 => &mut known[4..42],
            0x03 => &mut known[42..54],
            0x14 => &mut known[54..62],
            0x13 => &mut known[62..74],
            _ => continue,
        };
        if slot[3] != 0 || slot.len() != entry.len() {
            return false;
        }
        slot.copy_from_slice(entry);
    }
    matches_page(&known, serial, target)
}

fn check_drive(
    dev: &dyn ScsiTransport,
    serial: &str,
    prior: Option<&Binding>,
    conflict: impl FnOnce(),
) -> Result<Option<Binding>> {
    verify_drive(dev, serial, prior).inspect_err(|error| {
        // A malformed live identity or a different port invalidates the
        // shared hint too. A transient transport failure drops the binding
        // without claiming that this path now belongs to a different unit.
        if matches!(
            error,
            TapeError::InvalidResponse { .. }
                | TapeError::Refused { .. }
                | TapeError::NotReady(_)
                | TapeError::OwnershipLost { .. }
                | TapeError::ScsiCommand { status: 0, .. }
        ) {
            conflict();
        }
    })
}

fn verify_drive(
    dev: &dyn ScsiTransport,
    serial: &str,
    prior: Option<&Binding>,
) -> Result<Option<Binding>> {
    let initiator = dev
        .pr_initiator_port()
        .filter(|p| *p != 0)
        .ok_or_else(invalid)?;
    let target = dev.opened_fc_target().ok_or_else(invalid)?;
    recheck_drive_ports(dev, target)?;
    if let Some(binding) = prior {
        if binding.initiator != initiator {
            return Err(invalid());
        }
    } else {
        let id = standard_inquiry(dev)?;
        if id.peripheral_type != PERIPHERAL_TYPE_TAPE || !is_td8(&id.vendor, &id.product) {
            return Err(invalid());
        }
        if id.revision != REVISION {
            // Cached firmware is only a hint. Reopen with the ordinary provider.
            return Ok(None);
        }
        if read_unit_serial_checked(dev, PERIPHERAL_TYPE_TAPE)? != serial {
            return Err(invalid());
        }
    }

    let mut buf = [0; 4096];
    let reply = dev
        .execute_read(
            &cdb::inquiry_vpd(0x83, 4096),
            &mut buf,
            FC_PORT_VPD_TIMEOUT_MS,
        )?
        .into_good()?;
    if reply.sense.received_len() != 0
        || !reply.valid_transfer_count()
        || reply.transferred > buf.len()
    {
        return Err(TapeError::ScsiCommand {
            status: reply.status,
            sense_key: reply.sense.sense_key,
            asc: reply.sense.asc,
            ascq: reply.sense.ascq,
            sense: Some(Box::new(reply.sense)),
        });
    }
    let raw = &buf[..reply.transferred];
    let page = <[u8; 74]>::try_from(raw)
        .ok()
        .filter(|p| matches_page(p, serial, target));
    let Some(page) = page.filter(|p| prior.is_none_or(|b| &b.page == p)) else {
        if prior.is_none() && alternate_layout(raw, serial, target) {
            return Ok(None);
        }
        return Err(invalid());
    };
    if dev.pr_initiator_port() != Some(initiator)
        || !dev.pr_target_port().is_some_and(|p| {
            p.wwpn == target
                && p.relative_id
                    .is_none_or(|r| r.to_be_bytes() == page[60..62])
        })
    {
        return Err(invalid());
    }
    Ok(Some(Binding { initiator, page }))
}

// The kernel cache selects a candidate only. It cannot satisfy a probe.
fn candidate<'a>(
    snapshot: &'a SgPathSnapshot,
    spec: &'a DynamicDeviceSpec,
) -> Option<(&'a SgPathObservation, &'a SgPathIdentity)> {
    let mut paths = snapshot.known_scope(spec);
    let path = paths.next()?;
    let id = path.identity.as_ref().ok()?;
    if paths.next().is_some()
        || snapshot.unresolved_scope(spec).next().is_some()
        || path.node_identity.is_none()
        || id.peripheral_type != Some(PERIPHERAL_TYPE_TAPE)
        || !matches!(id.wwpn, Ok(Some(_)))
    {
        return None;
    }
    Some((path, id))
}

fn supported(id: &SgPathIdentity, serial: &str) -> bool {
    let Ok(standard) = std::fs::read(id.device.join("inquiry")) else {
        return false;
    };
    let Some(page): Option<[u8; 74]> = std::fs::read(id.device.join("vpd_pg83"))
        .ok()
        .and_then(|v| v.try_into().ok())
    else {
        return false;
    };
    let Some(target) = id
        .wwpn
        .as_ref()
        .ok()
        .and_then(Option::as_ref)
        .and_then(|s| s.strip_prefix("0x"))
        .and_then(|s| u64::from_str_radix(s, 16).ok())
    else {
        return false;
    };
    standard.get(8..32) == Some(MODEL)
        && standard.get(32..36) == Some(REVISION.as_bytes())
        && matches_page(&page, serial, target)
}

pub(super) fn periodic(spec: &DynamicDeviceSpec, requires_fc: bool) -> Option<PeriodicDriveProbe> {
    let [serial] = spec.drive_serials.as_slice() else {
        return None;
    };
    if !requires_fc
        || spec.changer_serial.is_some()
        || spec.changer_target_port.is_some()
        || !spec.registered_models.is_empty()
        || serial.len() != 10
        || !spec
            .expected_model
            .as_ref()
            .is_some_and(|(v, p)| is_td8(v, p))
    {
        return None;
    }
    let spec = spec.clone();
    let mut previous: Option<(SgPathObservation, Binding)> = None;
    Some(Box::new(move |busy| {
        let prior = previous.take();
        let full = || {
            SgDeviceProviderFactory
                .open_actor_drive(&spec, true)
                .map(|_| DriveProbeKind::Full)
        };
        if !busy {
            return full();
        }
        let (snapshot, _) = current_sg_snapshot()?;
        let Some((path, id)) = candidate(&snapshot, &spec) else {
            return full();
        };
        let serial = &spec.drive_serials[0];
        let baseline = match prior.as_ref() {
            Some((original, binding)) if original == path => Some(binding),
            _ if supported(id, serial) => None,
            _ => return full(),
        };
        let device = id.open_verified(&path.path, path.path.to_str().ok_or_else(invalid)?)?;
        let Some(binding) = check_drive(&device, serial, baseline, || {
            remember_sg_serial(path.path.clone(), id.clone(), None);
        })?
        else {
            drop(device);
            return full();
        };
        let (after, _) = current_sg_snapshot()?;
        if !snapshot.has_same_scope(&after, &spec) {
            return Err(sg_topology_changed());
        }
        id.verify(
            &SgPathIdentity::capture(&path.path)?,
            &device.scsi_address()?,
        )?;
        let kind = if baseline.is_some() {
            DriveProbeKind::BoundVpd
        } else {
            DriveProbeKind::Full
        };
        previous = Some((path.clone(), binding));
        Ok(kind)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scsi::{sense::SenseInfo, transport::FcTargetPort};

    const SERIAL: &str = "1234567890";
    const TARGET: u64 = 0x5000_0000_0000_0003;

    struct Drive {
        log: Mutex<Vec<u8>>,
        page: Vec<u8>,
        sense: Vec<u8>,
        port: u64,
        revision: u8,
        short: Option<u8>,
    }
    fn drive() -> Drive {
        let mut page = vec![1, 0x83, 0, 70, 2, 1, 0, 34];
        page.extend(b"IBM     ULT3580-TD8     1234567890");
        page.extend([1, 3, 0, 8]);
        page.extend((TARGET - 2).to_be_bytes());
        page.extend([1, 0x94, 0, 4, 0, 0, 0, 2, 1, 0x93, 0, 8]);
        page.extend(TARGET.to_be_bytes());
        Drive {
            log: Default::default(),
            page,
            sense: vec![],
            port: TARGET,
            revision: b'0',
            short: None,
        }
    }
    impl ScsiTransport for Drive {
        fn identity(&self) -> &str {
            "test"
        }
        fn opened_fc_target(&self) -> Option<u64> {
            Some(TARGET)
        }
        fn pr_initiator_port(&self) -> Option<u64> {
            Some(7)
        }
        fn pr_target_port(&self) -> Option<FcTargetPort> {
            Some(FcTargetPort {
                wwpn: self.port,
                relative_id: None,
            })
        }
        fn execute_read(&self, cdb: &[u8], buf: &mut [u8], _: u32) -> Result<ScsiResult> {
            assert_eq!(cdb[0], 0x12);
            self.log.lock().unwrap().push(cdb[2]);
            let data: &[u8] = match cdb[2] {
                0 => b"\x01\x80\x06\x12\x1f\0\0\0IBM     ULT3580-TD8     KAH0",
                0x80 => b"\x01\x80\0\x0a1234567890",
                0x83 => &self.page,
                _ => unreachable!(),
            };
            buf[..data.len()].copy_from_slice(data);
            if cdb[2] == 0 {
                buf[35] = self.revision;
            }
            Ok(ScsiResult {
                status: 0,
                sense: SenseInfo::from_bytes(&self.sense),
                transferred: if Some(cdb[2]) == self.short {
                    3
                } else {
                    data.len()
                },
                duration_ms: 0,
            })
        }
        fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }
        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }
    }

    #[test]
    fn busy_round_requires_live_vpd_after_full_binding() {
        let d = drive();
        let binding = check_drive(&d, SERIAL, None, || panic!()).unwrap().unwrap();
        check_drive(&d, SERIAL, Some(&binding), || {}).unwrap();
        assert_eq!(*d.log.lock().unwrap(), [0, 128, 131, 131]);
        for pos in 0..74 {
            let mut d = drive();
            d.page[pos] ^= 1;
            assert!(
                check_drive(&d, SERIAL, Some(&binding), || {}).is_err(),
                "byte {pos}"
            );
            assert_eq!(*d.log.lock().unwrap(), [131]);
        }
        let mut d = drive();
        d.page.pop();
        assert!(check_drive(&d, SERIAL, Some(&binding), || {}).is_err());
        let mut d = drive();
        d.port += 1;
        assert!(check_drive(&d, SERIAL, Some(&binding), || {}).is_err());
        let mut d = drive();
        d.sense = vec![0x70, 0, 6, 0, 0, 0, 0, 0];
        assert!(check_drive(&d, SERIAL, Some(&binding), || {}).is_err());
    }

    #[test]
    fn stale_firmware_hint_falls_back_and_serial_conflict_invalidates() {
        let mut d = drive();
        d.revision = b'1';
        assert!(
            check_drive(&d, SERIAL, None, || panic!())
                .unwrap()
                .is_none()
        );
        let mut d = drive();
        let mut changed = false;
        assert!(check_drive(&d, "1234567891", None, || changed = true).is_err());
        assert!(changed);
        let binding = check_drive(&d, SERIAL, None, || panic!()).unwrap().unwrap();
        d.page[32] ^= 1;
        changed = false;
        assert!(check_drive(&d, SERIAL, Some(&binding), || changed = true).is_err());
        assert!(changed);
        let mut d = drive();
        d.page[61] = 3;
        assert!(check_drive(&d, SERIAL, None, || {}).is_err());
    }

    #[test]
    fn complete_other_layout_requires_full_open_but_conflict_still_stops() {
        let mut d = drive();
        let b = check_drive(&d, SERIAL, None, || panic!()).unwrap().unwrap();
        // Additional, well-framed vendor designator. Never learn it as a binding.
        d.page.extend([1, 0, 0, 4, 1, 2, 3, 4]);
        d.page[3] += 8;
        assert!(
            check_drive(&d, SERIAL, None, || panic!())
                .unwrap()
                .is_none()
        );
        assert!(check_drive(&d, SERIAL, Some(&b), || {}).is_err());
        d.page[32] ^= 1;
        let mut conflict = false;
        assert!(check_drive(&d, SERIAL, None, || conflict = true).is_err());
        assert!(conflict);
        d.page[32] ^= 1;
        d.page.pop();
        assert!(check_drive(&d, SERIAL, None, || {}).is_err());
    }

    #[test]
    fn path_conflict_and_truncation_revoke_shared_hint() {
        let mut d = drive();
        let mut b = check_drive(&d, SERIAL, None, || panic!()).unwrap().unwrap();
        let mut revoked = false;
        b.initiator += 1;
        assert!(check_drive(&d, SERIAL, Some(&b), || revoked = true).is_err());
        assert!(revoked);
        b.initiator -= 1;
        d.port += 1;
        revoked = false;
        assert!(check_drive(&d, SERIAL, Some(&b), || revoked = true).is_err());
        assert!(revoked);
        for page in [0, 0x80, 0x83] {
            let mut d = drive();
            d.short = Some(page);
            revoked = false;
            assert!(check_drive(&d, SERIAL, None, || revoked = true).is_err());
            assert!(revoked);
        }
    }

    #[test]
    fn full_binding_rejects_inconsistent_identifiers() {
        for pos in [
            0, 1, 3, 4, 5, 7, 8, 16, 32, 42, 43, 45, 46, 54, 55, 59, 61, 62, 63, 65, 73,
        ] {
            let mut d = drive();
            d.page[pos] ^= match pos {
                61 => 2,
                46 => 16,
                _ => 1,
            };
            assert!(check_drive(&d, SERIAL, None, || {}).is_err(), "byte {pos}");
        }
    }
}
