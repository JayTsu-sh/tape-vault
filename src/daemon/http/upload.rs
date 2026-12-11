//! 上传身份的编码与请求正文的长度、摘要校验。
use axum::body::Body;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use http_body_util::BodyExt;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::daemon::executor::ReadError;
use crate::managed_catalog::{ActiveFileRequest, ContentDigest};

/// Encode the immutable upload fields. The route, path and pool are supplied
/// by the URL; the execution epoch is always selected by the receiving owner.
pub(super) fn encode_intent(intent: &ActiveFileRequest) -> Result<String, &'static str> {
    let ContentDigest::Sha256(digest) = intent.expected_digest else {
        return Err("上传必须提供 SHA-256");
    };
    intent.ltfs_path().map_err(|_| "上传身份或路径无效")?;
    Ok(URL_SAFE_NO_PAD.encode(
        json!({
            "version":2, "namespace":intent.namespace.to_string(), "operation":intent.operation_id.to_string(),
            "epoch":intent.request_epoch, "parent":intent.parent.to_string(),
            "file":intent.file_id.to_string(), "previous":intent.expected_version,
            "barcode":intent.barcode, "size":intent.expected_size,
            "sha256":hex(&digest),
        })
        .to_string(),
    ))
}

pub(super) async fn receive(
    mut body: Body,
    file: std::fs::File,
    size: u64,
    expected: [u8; 32],
    timeout: std::time::Duration,
) -> Result<std::fs::File, ReadError> {
    let busy = |err: std::io::Error| ReadError::Busy(err.to_string());
    let mut file = tokio::fs::File::from_std(file);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut remaining = size;
    let mut sha = Sha256::new();
    while let Some(frame) = tokio::time::timeout_at(deadline, body.frame())
        .await
        .map_err(|_| ReadError::Busy("副本上传正文超时".into()))?
    {
        let data = frame
            .ok()
            .and_then(|frame| frame.into_data().ok())
            .ok_or_else(|| ReadError::Failed("副本上传正文不完整".into()))?;
        remaining = remaining
            .checked_sub(data.len() as u64)
            .ok_or_else(|| ReadError::Failed("副本上传超过声明长度".into()))?;
        sha.update(&data);
        file.write_all(&data).await.map_err(busy)?;
    }
    if remaining != 0 {
        return Err(ReadError::Failed("副本上传正文长度不足".into()));
    }
    if <[u8; 32]>::from(sha.finalize()) != expected {
        return Err(ReadError::Failed(
            "副本上传 SHA-256 与原归档请求不符".into(),
        ));
    }
    file.flush().await.map_err(busy)?;
    Ok(file.into_std().await)
}

pub(super) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut result, "{byte:02x}").expect("写入 String");
    }
    result
}
