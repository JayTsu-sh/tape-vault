//! HTTP 回传驱动器读取的结果，并将请求许可保留到读取或下载结束。
use std::sync::Arc;

use axum::{
    body::Body,
    http::{StatusCode, header},
    response::Response,
};
use serde_json::json;
use tokio::sync::OwnedSemaphorePermit;

use super::{download, json_reply as reply, with_permit};
use crate::daemon::{
    executor::{DeviceActivityAdmission, DeviceCatalog, ExecRequest, ReadError},
    runtime::RuntimeContext,
};

fn unavailable(reason: &str) -> Response {
    reply(StatusCode::SERVICE_UNAVAILABLE, json!({"error": reason}))
}

pub(super) fn held_file<P: Send + Unpin + 'static>(
    file: std::fs::File,
    range: Option<&str>,
    permit: P,
) -> Response {
    let mut response = Response::new(Body::empty());
    if let Err(error) = download::respond_file(&mut response, file, range) {
        return reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error":"read_failed", "detail":error.to_string()}),
        );
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
        .headers_mut()
        .insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
    let (parts, body) = response.into_parts();
    Response::from_parts(parts, with_permit(body, permit))
}

pub(super) async fn read_range_content(
    context: &Arc<RuntimeContext>,
    control: Option<&DeviceCatalog>,
    path: &str,
    pool: uuid::Uuid,
    owner: &crate::managed_catalog::DriveReadOwner,
    request: crate::daemon::media_read::range::RangeRequest,
    total: u64,
    permit: Arc<OwnedSemaphorePermit>,
) -> Option<Response> {
    use crate::daemon::media_read::range::StreamReadRequest;
    stream_loaded_content(
        context,
        control,
        owner,
        crate::daemon::executor::LoadedRead::File {
            path: path.into(),
            pool,
            object: None,
        },
        StreamReadRequest::Range(request),
        None,
        total,
        permit,
    )
    .await
}

pub(super) async fn stream_loaded_content(
    context: &Arc<RuntimeContext>,
    control: Option<&DeviceCatalog>,
    owner: &crate::managed_catalog::DriveReadOwner,
    target: crate::daemon::executor::LoadedRead,
    request: crate::daemon::media_read::range::StreamReadRequest,
    prepared: Option<crate::daemon::media_read::range::PreparedWholeRead>,
    total: u64,
    permit: Arc<OwnedSemaphorePermit>,
) -> Option<Response> {
    use crate::daemon::media_read::range::{RangeBody, RangeFrame, StreamReadRequest, pipe};
    let admission = match admit_read(control, owner).await {
        Ok(admission) => admission,
        Err(error) => return Some(unavailable(&error.to_string())),
    };
    let (output, mut receiver) = pipe(permit.clone(), context.wait_timeout);
    if context
        .exec
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .send(ExecRequest::FdbStreamLoaded {
            admission,
            target,
            owner: (owner.claim.round, owner.volume),
            request,
            prepared: prepared.map(Box::new),
            output,
        })
        .is_err()
    {
        return Some(unavailable("正文读取的设备线程已停止"));
    }
    let first = match tokio::time::timeout(context.wait_timeout, receiver.recv()).await {
        Ok(Some(RangeFrame::Data(first))) => first,
        Ok(Some(RangeFrame::Failed(error))) => return Some(unavailable(&error.to_string())),
        Ok(Some(RangeFrame::Unsupported)) => return None,
        Ok(None) => return Some(unavailable("正文读取未收到设备回执")),
        Err(_) => {
            return Some(reply(
                StatusCode::GATEWAY_TIMEOUT,
                json!({"error":"read_timeout"}),
            ));
        }
    };
    let len = match request {
        StreamReadRequest::Whole { length, .. } => length,
        range => {
            let (start, end) = range.range_bounds().expect("range request");
            end - start
        }
    };
    let mut response = Response::new(Body::new(RangeBody {
        first: Some(first),
        receiver,
        remaining: len,
        _permit: permit,
    }));
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, len.into());
    if let Some((start, end)) = request.range_bounds() {
        *response.status_mut() = StatusCode::PARTIAL_CONTENT;
        response.headers_mut().insert(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{total}", end - 1)
                .parse()
                .unwrap(),
        );
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    Some(response)
}

pub(super) async fn read_loaded_content<P: Send + Unpin + 'static>(
    drive: Arc<RuntimeContext>,
    control: Option<&DeviceCatalog>,
    owner: crate::managed_catalog::DriveReadOwner,
    target: crate::daemon::executor::LoadedRead,
    range: Option<String>,
    permit: P,
) -> Response {
    let admission = match admit_read(control, &owner).await {
        Ok(admission) => admission,
        Err(error) => return unavailable(&error.to_string()),
    };
    let timeout = drive.wait_timeout;
    let pending = tokio::task::spawn_blocking(move || {
        let (reply, received) = std::sync::mpsc::channel();
        let result = drive
            .exec
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(ExecRequest::ReadLoadedDrive {
                admission,
                round: owner.claim.round,
                volume: owner.volume,
                target,
                reply,
            })
            .map_err(|_| ReadError::Busy("驱动器执行线程已停止".into()))
            .and_then(|_| {
                received
                    .recv()
                    .map_err(|_| ReadError::Busy("驱动器读取回执已断开".into()))?
            });
        (result, permit)
    });
    read_completion(timeout, pending, range).await
}

async fn admit_read(
    control: Option<&DeviceCatalog>,
    owner: &crate::managed_catalog::DriveReadOwner,
) -> crate::managed_catalog::Result<Option<DeviceActivityAdmission>> {
    match control {
        Some(control) => DeviceActivityAdmission::begin(control, owner)
            .await
            .map(Some),
        None => Ok(None),
    }
}

async fn read_completion<P: Send + Unpin + 'static>(
    timeout: std::time::Duration,
    pending: tokio::task::JoinHandle<(std::result::Result<std::fs::File, ReadError>, P)>,
    range: Option<String>,
) -> Response {
    match tokio::time::timeout(timeout, pending).await {
        Ok(Ok((Ok(file), permit))) => held_file(file, range.as_deref(), permit),
        Ok(Ok((Err(error), _permit))) => reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error":"read_unavailable", "detail":error.to_string()}),
        ),
        Ok(Err(_)) => unavailable("owner 读取任务异常"),
        Err(_) => reply(StatusCode::GATEWAY_TIMEOUT, json!({"error":"read_timeout"})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt as _;
    use std::collections::HashMap;
    use tokio::sync::Semaphore;

    #[test]
    fn timed_out_read_keeps_its_queue_slot_until_executor_finishes() {
        use std::sync::{Mutex, mpsc};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let root =
                std::env::temp_dir().join(format!("fdb-http-timeout-{}", uuid::Uuid::new_v4()));
            let files = crate::daemon::file_service::FileService::new(root.clone()).unwrap();
            let (exec, received) = mpsc::channel();
            let (node, _) = mpsc::channel();
            let library = Arc::new(RuntimeContext {
                files,
                status: Arc::new(Mutex::new(Default::default())),
                exec: Mutex::new(exec),
                node: Mutex::new(node),
                client_addrs: HashMap::new(),
                wait_timeout: std::time::Duration::from_millis(30),
            });
            let slots = Arc::new(Semaphore::new(1));
            let owner = crate::managed_catalog::DriveReadOwner {
                drive: "DRV".into(),
                claim: crate::managed_catalog::DeviceClaim { node: 1, round: 1 },
                volume: uuid::Uuid::new_v4(),
            };
            let response = read_loaded_content(
                library,
                None,
                owner,
                crate::daemon::executor::LoadedRead::File {
                    path: "/a".into(),
                    pool: uuid::Uuid::new_v4(),
                    object: None,
                },
                None,
                slots.clone().try_acquire_owned().unwrap(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
            assert_eq!(
                slots.available_permits(),
                0,
                "HTTP 超时不能释放尚在执行器中的请求名额"
            );
            let request = received
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            let ExecRequest::ReadLoadedDrive { reply, .. } = request else {
                panic!("没有返回文件的逐驱读取");
            };
            reply.send(Err(ReadError::Busy("完成".into()))).unwrap();
            let returned = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                slots.clone().acquire_owned(),
            )
            .await
            .unwrap()
            .unwrap();
            drop(returned);
            assert_eq!(slots.available_permits(), 1);
            std::fs::remove_dir_all(root).unwrap();
        });
    }

    #[test]
    fn verified_file_range_holds_admission_through_download() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let root =
                std::env::temp_dir().join(format!("fdb-http-range-{}", uuid::Uuid::new_v4()));
            let files = crate::daemon::file_service::FileService::new(root.clone()).unwrap();
            for (range, code, expected, content_range) in [
                (None, 200, &b"abcdef"[..], None),
                (Some("bytes=1-3"), 206, &b"bcd"[..], Some("bytes 1-3/6")),
                (Some("bytes=-2"), 206, &b"ef"[..], Some("bytes 4-5/6")),
                (Some("bytes=6-"), 416, &b""[..], Some("bytes */6")),
            ] {
                use std::io::Write as _;
                let mut file = files.read_spool().unwrap();
                file.write_all(b"abcdef").unwrap();
                let slots = Arc::new(Semaphore::new(1));
                let permit = slots.clone().try_acquire_owned().unwrap();
                let response = held_file(file, range, permit);
                assert_eq!(response.status().as_u16(), code);
                assert_eq!(
                    response
                        .headers()
                        .get(header::CONTENT_RANGE)
                        .map(|v| v.to_str().unwrap()),
                    content_range
                );
                assert_eq!(slots.available_permits(), 0);
                let bytes = response.into_body().collect().await.unwrap().to_bytes();
                if code != 416 {
                    assert_eq!(&bytes[..], expected);
                }
                assert_eq!(slots.available_permits(), 1);
            }
            std::fs::remove_dir_all(root).unwrap();
        });
    }
}
