use super::ReadError;
use crate::managed_catalog::{ActiveFileRequest, ContentDigest};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::os::fd::AsRawFd;

pub(in crate::daemon) fn verify_spool(
    file: &std::fs::File,
    intent: &ActiveFileRequest,
    limit: u64,
) -> std::result::Result<(), ReadError> {
    let metadata = file
        .metadata()
        .map_err(|error| ReadError::Failed(error.to_string()))?;
    if !metadata.is_file() || metadata.len() != intent.expected_size || metadata.len() > limit {
        return Err(ReadError::Failed("上传长度或暂存预算不匹配".into()));
    }
    let ContentDigest::Sha256(expected) = intent.expected_digest else {
        return Err(ReadError::Failed("FDB 上传必须提供 SHA-256".into()));
    };
    // Reopening the descriptor starts an independent cursor without retaining
    // a pathname that could be replaced while the request is queued.
    let mut input = std::fs::File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))
        .map_err(|error| ReadError::Failed(error.to_string()))?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        let n = input
            .read(&mut buffer)
            .map_err(|error| ReadError::Failed(error.to_string()))?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    if <[u8; 32]>::from(hash.finalize()) != expected {
        return Err(ReadError::Failed("上传 SHA-256 不匹配".into()));
    }
    Ok(())
}
