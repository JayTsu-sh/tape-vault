use std::io::Write;
use std::os::fd::AsRawFd;

const APPROVED_PRIVATE_CLUSTER: &[u8] =
    b"reclaimperf:1abcb7e07fe680bf589bc53bc375c62b@127.0.0.1:44247\n";

struct PrivateCluster {
    path: String,
    _sealed: std::fs::File,
}

impl PrivateCluster {
    fn seal(bytes: &[u8]) -> std::io::Result<Self> {
        if !private_cluster_bytes_valid(bytes) {
            return Err(std::io::Error::other(
                "只允许原任务完整固定private FDB cluster bytes",
            ));
        }
        let name = std::ffi::CString::new("reclaim-benchmark-private-cluster").unwrap();
        let fd = nix::sys::memfd::memfd_create(
            name.as_c_str(),
            nix::sys::memfd::MemFdCreateFlag::MFD_CLOEXEC
                | nix::sys::memfd::MemFdCreateFlag::MFD_ALLOW_SEALING,
        )
        .map_err(std::io::Error::other)?;
        let mut file = std::fs::File::from(fd);
        file.write_all(bytes)?;
        use nix::fcntl::{FcntlArg, SealFlag, fcntl};
        fcntl(
            file.as_raw_fd(),
            FcntlArg::F_ADD_SEALS(
                SealFlag::F_SEAL_WRITE
                    | SealFlag::F_SEAL_GROW
                    | SealFlag::F_SEAL_SHRINK
                    | SealFlag::F_SEAL_SEAL,
            ),
        )
        .map_err(std::io::Error::other)?;
        Ok(Self {
            path: format!("/proc/self/fd/{}", file.as_raw_fd()),
            _sealed: file,
        })
    }
}
fn private_cluster_bytes_valid(raw: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(raw) else {
        return false;
    };
    let Some((description, coordinators)) = text
        .strip_suffix('\n')
        .and_then(|text| text.split_once('@'))
    else {
        return false;
    };
    if description.split(':').count() != 2 || coordinators.split(',').count() != 1 {
        return false;
    }
    coordinators
        .parse::<std::net::SocketAddr>()
        .is_ok_and(|address| address == std::net::SocketAddr::from(([127, 0, 0, 1], 44247)))
        && raw == APPROVED_PRIVATE_CLUSTER
}
#[test]
fn public_gate_cluster_pin_accepts_only_original_bytes() {
    assert!(private_cluster_bytes_valid(APPROVED_PRIVATE_CLUSTER));
    for bytes in [
        b"other:other@127.0.0.1:44247\n".as_slice(),
        b"reclaimperf:1abcb7e07fe680bf589bc53bc375c62b@127.0.0.1:44247,10.131.7.207:4500\n"
            .as_slice(),
        b"reclaimperf:1abcb7e07fe680bf589bc53bc375c62b@127.0.0.1:442470\n".as_slice(),
        b"reclaimperf:1abcb7e07fe680bf589bc53bc375c62b@127.0.0.1:44247\r\n".as_slice(),
    ] {
        assert!(!private_cluster_bytes_valid(bytes));
        assert!(PrivateCluster::seal(bytes).is_err());
    }
    let pin = PrivateCluster::seal(APPROVED_PRIVATE_CLUSTER).unwrap();
    assert_eq!(std::fs::read(&pin.path).unwrap(), APPROVED_PRIVATE_CLUSTER);
    use nix::fcntl::{FcntlArg, fcntl};
    assert_eq!(
        fcntl(pin._sealed.as_raw_fd(), FcntlArg::F_GET_SEALS).unwrap(),
        15
    );
}
