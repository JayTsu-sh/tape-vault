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

/// Replica mode keeps its complete-record admission rule.
pub(super) async fn receive_direct(
    body: Body,
    sender: crate::daemon::executor::write_queue::DirectSender,
    size: u64,
    expected: [u8; 32],
    timeout: std::time::Duration,
) -> Result<(), ReadError> {
    const BLOCK: usize = crate::tape::commands::BATCH_RECORD_BYTES;
    if size == 0 || !size.is_multiple_of(BLOCK as u64) {
        return Err(ReadError::Failed("副本直写必须是完整记录".into()));
    }
    receive_stream(body, sender, size, expected, timeout).await
}

/// Keep the final (possibly short) record and EOF private until the declared
/// digest and exact byte count match. A closed channel is never successful EOF.
pub(super) async fn receive_stream(
    mut body: Body,
    sender: crate::daemon::executor::write_queue::DirectSender,
    size: u64,
    expected: [u8; 32],
    timeout: std::time::Duration,
) -> Result<(), ReadError> {
    const BLOCK: usize = crate::tape::commands::BATCH_RECORD_BYTES;
    if size == 0 {
        return Err(ReadError::Failed("流式上传不能为空".into()));
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let mut remaining = size;
    let mut hash = Sha256::new();
    let mut block = Vec::with_capacity(BLOCK);
    let transfer = async {
        while let Some(frame) = body.frame().await {
            let data = frame
                .ok()
                .and_then(|frame| frame.into_data().ok())
                .ok_or_else(|| ReadError::Failed("流式上传正文不完整".into()))?;
            remaining = remaining
                .checked_sub(data.len() as u64)
                .ok_or_else(|| ReadError::Failed("流式上传超过声明长度".into()))?;
            hash.update(&data);
            let mut rest = data.as_ref();
            while !rest.is_empty() {
                let (head, tail) = rest.split_at(rest.len().min(BLOCK - block.len()));
                block.extend_from_slice(head);
                rest = tail;
                if block.len() == BLOCK && (remaining != 0 || !rest.is_empty()) {
                    sender
                        .send_record(block)
                        .await
                        .map_err(|e| ReadError::Busy(e.to_string()))?;
                    block = Vec::with_capacity(BLOCK);
                }
            }
        }
        if remaining != 0 || <[u8; 32]>::from(hash.finalize()) != expected {
            return Err(ReadError::Failed(
                "流式上传长度或 SHA-256 与原归档请求不符".into(),
            ));
        }
        sender
            .send_chunk(block)
            .await
            .map_err(|e| ReadError::Busy(e.to_string()))?;
        sender
            .finish()
            .await
            .map_err(|e| ReadError::Busy(e.to_string()))
    };
    tokio::time::timeout_at(deadline, transfer)
        .await
        .map_err(|_| ReadError::Busy("流式上传正文超时".into()))?
}

pub(super) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut result, "{byte:02x}").expect("写入 String");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::executor::write_queue::WriteBody;
    use std::io::Read;

    #[tokio::test]
    async fn native_stream_withholds_short_tail_until_verified() {
        let block = crate::tape::commands::BATCH_RECORD_BYTES;
        let data = vec![0x32; 2 * block + 17];
        for valid in [true, false] {
            let (body, sender) = WriteBody::stream();
            let crate::daemon::media_write::UploadSource::Direct(source) = body.media_source()
            else {
                unreachable!()
            };
            let consumer = tokio::task::spawn_blocking(move || {
                let mut bytes = Vec::new();
                let read = source.open().and_then(|mut r| r.read_to_end(&mut bytes));
                (read, bytes)
            });
            let expected = if valid {
                Sha256::digest(&data).into()
            } else {
                [0; 32]
            };
            let result = receive_stream(
                Body::from(data.clone()),
                sender,
                data.len() as u64,
                expected,
                std::time::Duration::from_secs(5),
            )
            .await;
            let (read, bytes) = consumer.await.unwrap();
            if valid {
                result.unwrap();
                read.unwrap();
                assert_eq!(bytes, data);
            } else {
                assert!(result.is_err() && read.is_err());
                assert!(bytes.len() <= 2 * block);
            }
        }
    }

    #[tokio::test]
    async fn replica_direct_receiver_verifies_final_record_and_eof() {
        let block = crate::tape::commands::BATCH_RECORD_BYTES;
        let data = vec![0x37; 3 * block];
        let digest = Sha256::digest(&data).into();
        for (size, valid) in [
            (data.len(), true),
            (data.len() - 1, false),
            (data.len(), false),
        ] {
            let mut payload = data.clone();
            payload.resize(size, 0);
            if !valid {
                payload[0] ^= 1;
            }
            let (body, sender) = WriteBody::stream();
            let crate::daemon::media_write::UploadSource::Direct(source) = body.media_source()
            else {
                panic!("direct source")
            };
            let consumer = tokio::task::spawn_blocking(move || {
                let mut bytes = Vec::new();
                let result = match source.open() {
                    Ok(mut reader) => reader.read_to_end(&mut bytes),
                    Err(error) => Err(error),
                };
                (result, bytes)
            });
            let result = receive_direct(
                Body::from(payload),
                sender,
                data.len() as u64,
                digest,
                std::time::Duration::from_secs(5),
            )
            .await;
            let (read, bytes) = consumer.await.unwrap();
            if valid {
                result.unwrap();
                read.unwrap();
                assert_eq!(bytes, data);
            } else {
                assert!(matches!(result, Err(ReadError::Failed(_))));
                assert!(read.is_err());
                assert!(bytes.len() < data.len());
            }
        }
    }
}
