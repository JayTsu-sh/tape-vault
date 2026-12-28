//! 匿名 path-style S3 入口，使用活动目录和当前设备执行许可。
use sha2::{Digest, Sha256};

/// 不依赖池名称，改名、owner 接管及多库同名/同 UUID 均不改变或混淆身份。
pub fn bucket_name(library: &str, pool: &str) -> String {
    let mut hash = Sha256::new();
    hash.update((library.len() as u64).to_be_bytes());
    hash.update(library.as_bytes());
    hash.update(pool.as_bytes());
    format!("pool-{}", &format!("{:x}", hash.finalize())[..56])
}

/// Stable bucket identity for a pool belonging to an explicit logical library.
#[cfg(feature = "fdb")]
pub fn logical_bucket_name(library: &str, logical: uuid::Uuid, pool: uuid::Uuid) -> String {
    bucket_name(library, &format!("{logical}/{pool}"))
}

#[cfg(feature = "fdb")]
mod limit;
#[cfg(feature = "fdb")]
pub use limit::RequestLimit;
/// Polled only by the inline HTTP/1 service while its connection owns the
/// socket. Removed from the request before any forwarding or spawned task.
#[cfg(feature = "fdb")]
#[derive(Clone, Copy)]
pub(super) struct PutPeer(pub(super) std::os::fd::RawFd);
#[cfg(feature = "fdb")]
mod service;
#[cfg(feature = "fdb")]
pub use service::{
    drive_ha_router_with_registry, drive_recall_router, drive_write_router, loaded_drive_router,
    serve_with_drive_ha, serve_with_drive_ha_registry, serve_with_drive_ha_registry_limited,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_identity_includes_library_and_is_dns_compatible() {
        let a = bucket_name("A", "P");
        assert_eq!(a, bucket_name("A", "P"));
        assert_ne!(a, bucket_name("B", "P"));
        assert_ne!(bucket_name("AB", "C"), bucket_name("A", "BC"));
        assert!((3..=63).contains(&a.len()));
        assert!(
            a.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        );
    }
}
