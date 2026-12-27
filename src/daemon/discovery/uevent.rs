//! Positive evidence for irrelevant kernel events between SG snapshots.
//!
//! A missing message, unknown subsystem, unexpected sender or overflow makes
//! the interval uncertain. Only a complete sequence of native NVMe block
//! events is currently sufficient to preserve an existing tape path proof.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use nix::libc;

#[derive(Debug, Clone, Copy)]
struct Event {
    sequence: u64,
    unrelated: bool,
}

fn parse_event(message: &[u8]) -> Option<Event> {
    if message.last() != Some(&0) {
        return None;
    }
    let mut fields = message.split(|byte| *byte == 0);
    let (header_action, header_path) = std::str::from_utf8(fields.next()?).ok()?.split_once('@')?;
    let mut sequence = None;
    let mut subsystem = None;
    let mut action = None;
    let mut path = None;
    let mut name = None;
    let mut device_type = None;
    for field in fields {
        let Some((key, value)) = std::str::from_utf8(field).ok()?.split_once('=') else {
            continue;
        };
        let previous = match key {
            "SEQNUM" => sequence.replace(value),
            "SUBSYSTEM" => subsystem.replace(value),
            "ACTION" => action.replace(value),
            "DEVPATH" => path.replace(value),
            "DEVNAME" => name.replace(value),
            "DEVTYPE" => device_type.replace(value),
            _ => continue,
        };
        if previous.is_some() {
            return None;
        }
    }
    let unrelated = subsystem == Some("block")
        && action == Some(header_action)
        && path == Some(header_path)
        && matches!(action, Some("add" | "remove" | "change"))
        && name.zip(path).is_some_and(|(name, path)| {
            native_nvme_name(name, device_type)
                && path.starts_with("/devices/")
                && path.contains("/nvme/")
                && path.rsplit('/').next() == Some(name)
        });
    Some(Event {
        sequence: sequence?.parse().ok()?,
        unrelated,
    })
}

fn native_nvme_name(name: &str, device_type: Option<&str>) -> bool {
    let digits = |value: &str| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
    let Some((controller, namespace)) = name
        .strip_prefix("nvme")
        .and_then(|name| name.split_once('n'))
    else {
        return false;
    };
    digits(controller)
        && match device_type {
            Some("disk") => digits(namespace),
            Some("partition") => namespace
                .split_once('p')
                .is_some_and(|(ns, part)| digits(ns) && digits(part)),
            _ => false,
        }
}

/// The most recent positively observed sequence and the last unsafe boundary.
/// An interval can be certified only when it contains neither a gap nor an
/// event that could affect a tape path. No unbounded event history is needed.
struct Watermark {
    through: u64,
    unsafe_through: u64,
}

impl Watermark {
    fn new(sequence: u64) -> Self {
        Self {
            through: sequence,
            unsafe_through: sequence,
        }
    }

    fn observe(&mut self, event: Event) {
        if event.sequence <= self.through {
            return;
        }
        if self.through.checked_add(1) != Some(event.sequence) || !event.unrelated {
            self.unsafe_through = event.sequence;
        }
        self.through = event.sequence;
    }

    fn uncertain(&mut self, sequence: u64) {
        self.through = self.through.max(sequence);
        self.unsafe_through = self.through;
    }

    fn covers(&self, from: u64, to: u64) -> bool {
        from < to && self.through >= to && self.unsafe_through <= from
    }
}

pub(super) struct KernelEvents {
    fd: OwnedFd,
    watermark: Watermark,
}

impl KernelEvents {
    pub(super) fn open() -> io::Result<Self> {
        // SAFETY: valid Linux netlink socket parameters; ownership moves to OwnedFd.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                libc::NETLINK_KOBJECT_UEVENT,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: a zeroed sockaddr_nl with family and multicast group set is
        // a valid bind address, pid zero requests a kernel-assigned port.
        let mut address: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        address.nl_family = libc::AF_NETLINK as u16;
        address.nl_groups = 1;
        if unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&address as *const libc::sockaddr_nl).cast(),
                std::mem::size_of_val(&address) as libc::socklen_t,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        // Subscribe before reading the kernel sequence. Old queued events at
        // or below this baseline are ignored, and any later gap is unsafe.
        let sequence = std::fs::read_to_string("/sys/kernel/uevent_seqnum")?
            .trim()
            .parse()
            .map_err(|_| io::Error::other("invalid kernel uevent sequence"))?;
        Ok(Self {
            fd,
            watermark: Watermark::new(sequence),
        })
    }

    pub(super) fn unrelated_between(&mut self, from: u64, to: u64) -> bool {
        // Bounded nonblocking drain. Incomplete coverage, kernel ENOBUFS,
        // read errors and a truncated datagram all retain the old protection.
        for _ in 0..1024 {
            if self.watermark.through >= to {
                break;
            }
            let mut message = [0u8; 8192];
            let mut sender: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
            let mut length = std::mem::size_of_val(&sender) as libc::socklen_t;
            // SAFETY: message and sender are valid writable buffers with their
            // exact sizes. MSG_TRUNC exposes an oversized datagram.
            let n = unsafe {
                libc::recvfrom(
                    self.fd.as_raw_fd(),
                    message.as_mut_ptr().cast(),
                    message.len(),
                    libc::MSG_DONTWAIT | libc::MSG_TRUNC,
                    (&mut sender as *mut libc::sockaddr_nl).cast(),
                    &mut length,
                )
            };
            if n <= 0
                || n as usize > message.len()
                || length as usize != std::mem::size_of_val(&sender)
                || sender.nl_family != libc::AF_NETLINK as u16
                || sender.nl_pid != 0
            {
                self.watermark.uncertain(to);
                break;
            }
            let Some(event) = parse_event(&message[..n as usize]) else {
                self.watermark.uncertain(to);
                break;
            };
            self.watermark.observe(event);
        }
        if self.watermark.through < to {
            self.watermark.uncertain(to);
        }
        self.watermark.covers(from, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NVME: &[u8] = b"change@/devices/pci0000:00/nvme/nvme8/nvme8n1\0ACTION=change\0DEVPATH=/devices/pci0000:00/nvme/nvme8/nvme8n1\0SUBSYSTEM=block\0DEVNAME=nvme8n1\0DEVTYPE=disk\0SEQNUM=101\0";
    const SG: &[u8] = b"change@/devices/host2/target2:0:0/2:0:0:0/scsi_generic/sg2\0ACTION=change\0DEVPATH=/devices/host2/target2:0:0/2:0:0:0/scsi_generic/sg2\0SUBSYSTEM=scsi_generic\0DEVNAME=sg2\0SEQNUM=102\0";

    #[test]
    fn only_complete_native_nvme_intervals_can_preserve_the_scope() {
        let mut observed = Watermark::new(100);
        observed.observe(parse_event(NVME).unwrap());
        assert!(observed.covers(100, 101));
        observed.observe(parse_event(SG).unwrap());
        assert!(!observed.covers(100, 102));
        assert!(!observed.covers(101, 102));
        // Even if a path disappears and reappears by the next snapshot,
        // a real SG event in the interval invalidates the old proof.
        observed.observe(Event {
            sequence: 103,
            unrelated: true,
        });
        assert!(!observed.covers(100, 103));
        assert!(observed.covers(102, 103));
    }

    #[test]
    fn native_partition_event_requires_matching_header_and_device_type() {
        let partition = b"add@/devices/pci0000:00/nvme/nvme8/nvme8n1/nvme8n1p1\0ACTION=add\0DEVPATH=/devices/pci0000:00/nvme/nvme8/nvme8n1/nvme8n1p1\0SUBSYSTEM=block\0DEVNAME=nvme8n1p1\0DEVTYPE=partition\0SEQNUM=104\0";
        assert!(parse_event(partition).unwrap().unrelated);
        let mismatched = String::from_utf8(partition.to_vec())
            .unwrap()
            .replacen("add@", "remove@", 1);
        assert!(!parse_event(mismatched.as_bytes()).unwrap().unrelated);
        assert!(parse_event(&partition[..partition.len() - 1]).is_none());
    }

    #[test]
    fn gaps_malformed_messages_and_overflow_are_uncertain() {
        let mut observed = Watermark::new(100);
        observed.observe(Event {
            sequence: 102,
            unrelated: true,
        });
        assert!(!observed.covers(100, 102));
        assert!(!observed.covers(102, 103));
        observed.uncertain(103);
        observed.observe(Event {
            sequence: 104,
            unrelated: true,
        });
        assert!(!observed.covers(102, 104));
        assert!(observed.covers(103, 104));
        assert!(parse_event(b"change@/devices/nvme\0SUBSYSTEM=block\0").is_none());
        assert!(parse_event(b"change@/devices/nvme\0SEQNUM=101\0SEQNUM=102\0").is_none());
        assert!(!parse_event(b"change@/devices/host2/target2/sg2\0ACTION=change\0SUBSYSTEM=block\0DEVNAME=nvme8n1\0DEVPATH=/devices/host2/target2/sg2\0SEQNUM=101\0").unwrap().unrelated);
    }
}
