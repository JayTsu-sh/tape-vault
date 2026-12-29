//! 上传身份的编码与请求正文的长度、摘要校验。
use axum::body::Body;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use http_body_util::BodyExt;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::daemon::executor::ReadError;
use crate::daemon::executor::write_queue::{DirectRecord, DirectSender, RecordDestination};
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
    sender: DirectSender,
    size: u64,
    expected: [u8; 32],
    timeout: std::time::Duration,
) -> Result<(), ReadError> {
    const BLOCK: usize = crate::tape::commands::BATCH_RECORD_BYTES;
    if size == 0 || !size.is_multiple_of(BLOCK as u64) {
        return Err(ReadError::Failed("副本直写必须是完整记录".into()));
    }
    receive_records(
        body,
        sender,
        size,
        Some(expected),
        timeout,
        RecordDestination::WholeRecords,
    )
    .await
}

/// Keep the final (possibly short) record and EOF private until the declared
/// digest and exact byte count match. A closed channel is never successful EOF.
pub(in crate::daemon) async fn receive_stream(
    body: Body,
    sender: DirectSender,
    size: u64,
    expected: [u8; 32],
    timeout: std::time::Duration,
) -> Result<(), ReadError> {
    receive_records(
        body,
        sender,
        size,
        Some(expected),
        timeout,
        RecordDestination::Drive(size),
    )
    .await
}

/// Only the synthesized concurrent Range session calls this receiver. Its
/// lanes verify the original part commitments; the recovery actor independently
/// verifies all parts and the full original SHA against media plus suffix.
pub(in crate::daemon) async fn receive_verified_range_suffix(
    body: Body,
    sender: DirectSender,
    size: u64,
    timeout: std::time::Duration,
) -> Result<(), ReadError> {
    receive_records(
        body,
        sender,
        size,
        None,
        timeout,
        RecordDestination::Drive(size),
    )
    .await
}

async fn receive_records(
    mut body: Body,
    sender: DirectSender,
    size: u64,
    expected: Option<[u8; 32]>,
    timeout: std::time::Duration,
    destination: RecordDestination,
) -> Result<(), ReadError> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut remaining = size;
    let mut hash = Sha256::new();
    let mut block = DirectRecord::default();
    let transfer = async {
        while let Some(frame) = body.frame().await {
            let mut data = frame
                .ok()
                .and_then(|frame| frame.into_data().ok())
                .ok_or_else(|| ReadError::Failed("流式上传正文不完整".into()))?;
            remaining = remaining
                .checked_sub(data.len() as u64)
                .ok_or_else(|| ReadError::Failed("流式上传超过声明长度".into()))?;
            hash.update(&data);
            while !data.is_empty() {
                if let Some(record) = block
                    .take_ready(&mut data, remaining, destination)
                    .map_err(|e| ReadError::Busy(e.to_string()))?
                {
                    sender
                        .send_chunk(record)
                        .await
                        .map_err(|e| ReadError::Busy(e.to_string()))?;
                }
            }
        }
        if remaining != 0
            || expected.is_some_and(|expected| <[u8; 32]>::from(hash.finalize()) != expected)
        {
            return Err(ReadError::Failed(
                "流式上传长度或 SHA-256 与原归档请求不符".into(),
            ));
        }
        if !block.is_empty() {
            sender
                .send_chunk(block)
                .await
                .map_err(|e| ReadError::Busy(e.to_string()))?;
        }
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
    async fn tiny_http_fragments_do_not_pin_unbounded_backing_pages() {
        use bytes::Bytes;
        let block = crate::tape::commands::BATCH_RECORD_BYTES;
        let data = vec![0x32; block];
        // A one-byte slice may be the last owner of an entire receive page.
        let pages: Vec<_> = (0..512).map(|_| Bytes::from(vec![0x32; 4096])).collect();
        let frames: Vec<_> = pages
            .iter()
            .map(|page| page.slice(..1))
            .chain([Bytes::from(vec![0x32; block - pages.len()])])
            .collect();
        let (body, sender) = WriteBody::stream();
        receive_stream(
            Body::from_stream(futures_util::stream::iter(
                frames.into_iter().map(Ok::<_, std::io::Error>),
            )),
            sender,
            block as u64,
            Sha256::digest(&data).into(),
            std::time::Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(pages.iter().filter(|page| !page.is_unique()).count() <= 128);
        let WriteBody::Stream(source) = body else {
            unreachable!()
        };
        let mut received = Vec::new();
        source.open().unwrap().read_to_end(&mut received).unwrap();
        assert_eq!(received, data);
    }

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
    async fn detached_first_record_still_requires_exact_verified_tail_and_eof() {
        use bytes::Bytes;
        let block = crate::tape::commands::BATCH_RECORD_BYTES;
        let data = Bytes::from(
            (0..block + 3073)
                .map(|i| (i % 251) as u8)
                .collect::<Vec<_>>(),
        );
        let digest = Sha256::digest(&data).into();
        // The tail cannot reach the HTTP verifier until the consumer has
        // detached its first already aligned record.
        for fault in 0..4 {
            let (body, sender) = WriteBody::stream();
            let (resume, wait) = tokio::sync::oneshot::channel();
            let crate::daemon::media_write::UploadSource::Direct(source) = body.media_source()
            else {
                unreachable!()
            };
            let consumer = tokio::task::spawn_blocking(move || {
                let (mut reader, first) = source
                    .open_deferred_transfer((block + 3073) as u64, block, false)
                    .unwrap();
                let first = first.expect("fragmented first record owns the aligned buffer");
                resume.send(()).unwrap();
                let mut tail = Vec::new();
                let result = reader.read_to_end(&mut tail);
                (first.as_slice()[..block].to_vec(), tail, result)
            });
            let mut tail = data[block..].to_vec();
            match fault {
                0 => {}
                1 => tail.push(0),
                2 => {
                    tail.pop();
                }
                _ => *tail.last_mut().unwrap() ^= 1,
            }
            let first = data.slice(..block);
            let frames = futures_util::stream::iter(
                (0..block)
                    .step_by(19)
                    .map(move |i| Ok::<_, std::io::Error>(first.slice(i..(i + 19).min(block)))),
            );
            use futures_util::StreamExt;
            let frames = frames.chain(futures_util::stream::once(async move {
                wait.await.unwrap();
                Ok(Bytes::from(tail))
            }));
            let result = receive_stream(
                Body::from_stream(frames),
                sender,
                data.len() as u64,
                digest,
                std::time::Duration::from_secs(5),
            )
            .await;
            let (first, tail, read) = consumer.await.unwrap();
            assert_eq!(first, data[..block]);
            if fault == 0 {
                result.unwrap();
                read.unwrap();
                assert_eq!(tail, data[block..]);
            } else {
                assert!(result.is_err() && read.is_err());
                assert!(tail.is_empty(), "unverified final record escaped");
            }
        }
    }

    #[tokio::test]
    async fn legacy_read_keeps_fragmented_records_exact_with_whole_and_subrecord_destinations() {
        use bytes::Bytes;
        let block = crate::tape::commands::BATCH_RECORD_BYTES;
        let payload = Bytes::from(
            (0..2 * block + 17)
                .map(|i| (i % 251) as u8)
                .collect::<Vec<_>>(),
        );
        for piece_size in [block, 8191] {
            let (body, sender) = WriteBody::stream();
            let crate::daemon::media_write::UploadSource::Direct(source) = body.media_source()
            else {
                unreachable!()
            };
            let size = payload.len();
            let consumer = tokio::task::spawn_blocking(move || {
                let mut buffer = vec![0; size];
                let mut reader = source.open().unwrap();
                for record in buffer.chunks_mut(block) {
                    for piece in record.chunks_mut(piece_size) {
                        reader.read_exact(piece).unwrap();
                    }
                }
                assert_eq!(reader.read(&mut [0; 1]).unwrap(), 0);
                buffer
            });
            let input = payload.clone();
            let frames = futures_util::stream::iter(
                (0..size)
                    .step_by(19)
                    .map(move |i| Ok::<_, std::io::Error>(input.slice(i..(i + 19).min(size)))),
            );
            receive_stream(
                Body::from_stream(frames),
                sender,
                size as u64,
                Sha256::digest(&payload).into(),
                std::time::Duration::from_secs(5),
            )
            .await
            .unwrap();
            assert_eq!(consumer.await.unwrap(), payload);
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
