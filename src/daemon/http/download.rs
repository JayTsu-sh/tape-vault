//! 通过已核验的暂存文件发送有界下载。
use std::io::{Seek, SeekFrom};
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::{
    body::Body,
    http::{StatusCode, header},
    response::Response,
};
use serde_json::json;
use tokio_util::io::ReaderStream;

/// 暂存文件若在发送中意外截断，必须报告错误，不能把短内容当作成功结束。
struct DownloadFile(tokio::io::Take<tokio::fs::File>);

impl tokio::io::AsyncRead for DownloadFile {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let has_room = buf.remaining() > 0;
        match Pin::new(&mut self.0).poll_read(cx, buf) {
            Poll::Ready(Ok(()))
                if has_room && buf.filled().len() == before && self.0.limit() != 0 =>
            {
                Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "下载暂存内容不完整",
                )))
            }
            result => result,
        }
    }
}

/// 磁带读完后再发送；Range 从磁盘切片，内存不随文件大小增长。
pub(super) fn respond_file(
    conn: &mut Response,
    mut file: std::fs::File,
    range: Option<&str>,
) -> std::io::Result<()> {
    let total = file.metadata()?.len();
    let (start, end, partial) = match range.and_then(|r| parse_range(r, total)) {
        Some(Err(())) => {
            let body = format!("{}\n", json!({"error":"bad_range", "length":total}));
            *conn = Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, body.len())
                .header(header::CONNECTION, "close")
                .body(Body::from(body))
                .map_err(std::io::Error::other)?;
            conn.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes */{total}").parse().unwrap(),
            );
            return Ok(());
        }
        Some(Ok((start, end))) => (start, end, true),
        None => (0, total, false),
    };
    file.seek(SeekFrom::Start(start))?;
    let file = tokio::fs::File::from_std(file);
    let stream = ReaderStream::with_capacity(
        DownloadFile(tokio::io::AsyncReadExt::take(file, end - start)),
        256 * 1024,
    );
    let mut response = Response::builder()
        .status(if partial {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, end - start)
        .header(header::CONNECTION, "close");
    if partial {
        response = response.header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", start, end - 1, total),
        );
    }
    *conn = response
        .body(Body::from_stream(stream))
        .map_err(std::io::Error::other)?;
    Ok(())
}

/// 单段 `Range: bytes=a-b` / `bytes=a-` / `bytes=-n`，按全长 `total` 解析成 `[start, end)`。
/// 多段或写法不认识时返回 `None`（按 RFC 9110 可以当没有 Range，回整个文件）；
/// 起点越过文件末尾时返回 `Some(Err(()))`（416）。
pub(super) fn parse_range(v: &str, total: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = v.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        if n == 0 || total == 0 {
            return Some(Err(()));
        }
        return Some(Ok((total.saturating_sub(n), total)));
    }
    let start: u64 = a.parse().ok()?;
    let end = if b.is_empty() {
        total
    } else {
        b.parse::<u64>().ok()?.saturating_add(1).min(total)
    };
    if start >= total || end <= start {
        return Some(Err(()));
    }
    Some(Ok((start, end)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn truncated_download_is_an_error_instead_of_clean_eof() {
        let path = std::env::temp_dir().join(format!("http-spool-{}", uuid::Uuid::new_v4()));
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(path).unwrap();
        file.write_all(b"0123456789").unwrap();
        let truncator = file.try_clone().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut response = Response::new(Body::empty());
            respond_file(&mut response, file, None).unwrap();
            assert_eq!(response.headers()[header::CONTENT_LENGTH], "10");
            truncator.set_len(5).unwrap();
            let error = axum::body::to_bytes(response.into_body(), 100)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("下载暂存内容不完整"), "{error}");
        });
    }

    #[test]
    fn range_forms() {
        assert_eq!(parse_range("bytes=0-9", 100), Some(Ok((0, 10))));
        assert_eq!(parse_range("bytes=90-", 100), Some(Ok((90, 100))));
        assert_eq!(
            parse_range("bytes=95-200", 100),
            Some(Ok((95, 100))),
            "终点越过末尾就截到末尾"
        );
        assert_eq!(parse_range("bytes=-5", 100), Some(Ok((95, 100))));
        assert_eq!(parse_range("bytes=-500", 100), Some(Ok((0, 100))));
        assert_eq!(parse_range("bytes=100-", 100), Some(Err(())), "起点在末尾");
        assert_eq!(parse_range("bytes=5-2", 100), Some(Err(())));
        assert_eq!(parse_range("bytes=-0", 100), Some(Err(())));
        assert_eq!(parse_range("bytes=-5", 0), Some(Err(())));
        assert_eq!(parse_range("bytes=0-", 0), Some(Err(())));
        assert_eq!(parse_range("bytes=0-1,5-6", 100), None, "多段当没有 Range");
        assert_eq!(parse_range("items=0-1", 100), None);
    }
}
