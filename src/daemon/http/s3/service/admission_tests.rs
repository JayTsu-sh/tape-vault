//! Exercise the same S3 router as the listener, without a device or executor.
use super::*;
use futures_util::FutureExt;
use hyper::service::Service;
use hyper_util::service::TowerToHyperService;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Duration, timeout};

async fn connection() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    (client, listener.accept().await.unwrap().0)
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；不访问设备"]
async fn ordinary_put_admission() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let spool = std::env::temp_dir().join(format!("tape-s3-admission-{}", Uuid::new_v4()));
    let gateway = Arc::new(RuntimeContext {
        status: Default::default(),
        files: crate::daemon::file_service::FileService::new(spool.clone()).unwrap(),
        exec: std::sync::Mutex::new(std::sync::mpsc::channel().0),
        node: std::sync::Mutex::new(std::sync::mpsc::channel().0),
        client_addrs: Default::default(),
        wait_timeout: std::time::Duration::from_secs(1),
    });
    let limit = Arc::new(RequestLimit::default());
    limit.set(1).unwrap();
    let router = build_router_with_registry(
        catalog,
        http::DynamicLibraryRegistry::new_empty(),
        gateway,
        Default::default(),
        true,
        true,
        Default::default(),
        true,
        limit.clone(),
    );
    let service = TowerToHyperService::new(router.clone());
    let bucket = bucket_name("missing", &Uuid::new_v4().to_string());
    let put = || {
        Request::builder()
            .method("PUT")
            .uri(format!("/{bucket}/key"))
            .header(header::CONTENT_LENGTH, 1)
            .header(
                "x-amz-content-sha256",
                "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881",
            )
            .body(Body::from("x"))
            .unwrap()
    };

    // Let a short burst reach the catalog once a streaming response ends.
    let active = http::with_permit(Body::from("slow"), limit.acquire().unwrap());
    let mut next = std::pin::pin!(service.call(put()));
    assert!(next.as_mut().now_or_never().is_none());
    drop(active);
    assert_eq!(next.await.unwrap().status(), 404);

    let active = limit.acquire().unwrap();
    // An ordinary bucket can also carry an original operation UUID.
    // A recovery request must never join the new PUT wait queue.
    let mut original = put();
    original.headers_mut().insert(
        "x-tapers-operation",
        Uuid::new_v4().to_string().parse().unwrap(),
    );
    let rejected = service
        .call(original)
        .now_or_never()
        .expect("original PUT must not wait")
        .unwrap();
    assert_eq!(rejected.status(), 503);
    assert!(!rejected.headers().contains_key(header::RETRY_AFTER));
    let body = axum::body::to_bytes(rejected.into_body(), 1024)
        .await
        .unwrap();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("<Code>ServiceUnavailable</Code>")
    );

    for operation in ["invalid", "00000000-0000-0000-0000-000000000000"] {
        for request_bucket in [bucket.clone(), format!("replica-{}", Uuid::new_v4())] {
            let mut request = put();
            *request.uri_mut() = format!("/{request_bucket}/key").parse().unwrap();
            request
                .headers_mut()
                .insert("x-tapers-operation", operation.parse().unwrap());
            let response = service.call(request).now_or_never().unwrap().unwrap();
            assert_eq!(response.status(), 400);
            assert!(!response.headers().contains_key(header::RETRY_AFTER));
            let body = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap();
            assert!(
                std::str::from_utf8(&body)
                    .unwrap()
                    .contains("<Code>InvalidArgument</Code>")
            );
        }
    }

    let mut unconsumed = put();
    *unconsumed.body_mut() = Body::from_stream(futures_util::stream::poll_fn(
        |_| -> std::task::Poll<Option<Result<bytes::Bytes, std::io::Error>>> {
            panic!("排队时不能拉取正文")
        },
    ));
    let mut queued = Box::pin(service.call(unconsumed));
    assert!(queued.as_mut().now_or_never().is_none());
    // Local errors and other request classes must not be converted into a
    // retryable ordinary upload, even when both budgets are exhausted.
    let crc_metadata = |length| {
        let mut request = put();
        request.headers_mut().insert(
            "x-amz-checksum-crc32",
            "jNwWgw==".parse().unwrap(), // CRC32 of "x".
        );
        request
            .headers_mut()
            .insert("x-amz-meta-x", "a".repeat(length).parse().unwrap());
        request
    };
    let mut invalid_bucket = put();
    *invalid_bucket.uri_mut() = "/bad/key".parse().unwrap();
    let mut invalid_replica = put();
    *invalid_replica.uri_mut() = "/replica-not-a-uuid/key".parse().unwrap();
    let mut missing_length = put();
    missing_length.headers_mut().remove(header::CONTENT_LENGTH);
    let mut absent_sha = put();
    absent_sha.headers_mut().remove("x-amz-content-sha256");
    let mut md5_only = put();
    md5_only.headers_mut().remove("x-amz-content-sha256");
    md5_only.headers_mut().insert(
        "content-md5",
        "ndTkYSaMgDT1yFZOFVxnpg==".parse().unwrap(), // MD5 of "x".
    );
    let mut unsigned_sha = put();
    unsigned_sha
        .headers_mut()
        .insert("x-amz-content-sha256", "UNSIGNED-PAYLOAD".parse().unwrap());
    let mut invalid_sha = put();
    invalid_sha
        .headers_mut()
        .insert("x-amz-content-sha256", "bad".parse().unwrap());
    let mut invalid_digest = put();
    invalid_digest
        .headers_mut()
        .insert("content-md5", "invalid".parse().unwrap());
    let mut unsupported = put();
    unsupported
        .headers_mut()
        .insert(header::RANGE, "bytes=0-0".parse().unwrap());
    let put_key = |key: &str| {
        let mut request = put();
        *request.uri_mut() = format!("/{bucket}/{key}").parse().unwrap();
        request
    };
    // Decoded UTF-8 fills 255 bytes in one component, or 2048 bytes in
    // 1023 components including the leading slash of the pool-relative path.
    let max_name = "%E4%B8%AD".repeat(85);
    let max_path = format!("{}%E4%B8%AD", "a/".repeat(1022));
    let mut too_large = put();
    too_large
        .headers_mut()
        .insert(header::CONTENT_LENGTH, u64::MAX.into());
    let mut forwarded = put();
    forwarded
        .headers_mut()
        .insert("x-tapers-forwarded", 1.into());
    let mut replica = put();
    *replica.uri_mut() = format!("/replica-{}/key", Uuid::new_v4()).parse().unwrap();
    replica.headers_mut().insert(
        "x-tapers-operation",
        Uuid::new_v4().to_string().parse().unwrap(),
    );
    for (request, status, code) in [
        (crc_metadata(8130), 400, "MetadataTooLarge"),
        (crc_metadata(8069), 400, "MetadataTooLarge"),
        (invalid_bucket, 404, "NoSuchBucket"),
        (invalid_replica, 404, "NoSuchBucket"),
        (missing_length, 411, "MissingContentLength"),
        (absent_sha, 400, "InvalidDigest"),
        (md5_only, 400, "InvalidDigest"),
        (unsigned_sha, 400, "InvalidDigest"),
        (invalid_sha, 400, "InvalidDigest"),
        (invalid_digest, 400, "InvalidDigest"),
        (unsupported, 501, "NotImplemented"),
        (put_key("a//b"), 400, "InvalidArgument"),
        (put_key(&format!("{max_name}a")), 400, "InvalidArgument"),
        (put_key(&format!("{max_path}a")), 400, "InvalidArgument"),
        (
            put_key(&format!("{}a", "a/".repeat(1023))),
            400,
            "InvalidArgument",
        ),
        (too_large, 413, "EntityTooLarge"),
        (forwarded, 503, "ServiceUnavailable"),
        (replica, 503, "ServiceUnavailable"),
    ] {
        let response = service
            .call(request)
            .now_or_never()
            .expect("must not wait")
            .unwrap();
        assert_eq!(response.status(), status);
        assert!(!response.headers().contains_key(header::RETRY_AFTER));
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert!(
            std::str::from_utf8(&body)
                .unwrap()
                .contains(&format!("<Code>{code}</Code>"))
        );
    }
    for method in ["GET", "HEAD", "DELETE"] {
        let mut request = put();
        *request.method_mut() = method.parse().unwrap();
        let response = service
            .call(request)
            .now_or_never()
            .expect("must not wait")
            .unwrap();
        assert_eq!(response.status(), 503);
        assert!(!response.headers().contains_key(header::RETRY_AFTER));
    }
    // 8068 ASCII bytes plus the serialized keys and CRC32 binding fill
    // exactly 8192 bytes, so this request still reaches admission.
    for request in [crc_metadata(8068), put_key(&max_name), put_key(&max_path)] {
        let full = service
            .call(request)
            .now_or_never()
            .expect("queue full")
            .unwrap();
        assert_eq!(full.status(), 503);
        assert_eq!(full.headers()[header::RETRY_AFTER], "1");
        let body = axum::body::to_bytes(full.into_body(), 1024).await.unwrap();
        assert!(
            std::str::from_utf8(&body)
                .unwrap()
                .contains("<Code>SlowDown</Code>")
        );
    }
    drop(queued);

    // The HTTP/1 server must not solicit a body, even on the deadline path.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let headers = format!(
        "PUT /{bucket}/key HTTP/1.1\r\nHost: test\r\nContent-Length: 1\r\nx-amz-content-sha256: 2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881\r\nExpect: 100-continue\r\n\r\n"
    );
    let (mut client, server) = connection().await;
    let mut serving = Box::pin(http::serve_connection(
        server,
        router.clone(),
        http::ListenerKind::S3,
    ));
    client.write_all(headers.as_bytes()).await.unwrap();
    assert!(
        timeout(Duration::from_millis(5), &mut serving)
            .await
            .is_err()
    );
    drop(client);
    timeout(Duration::from_millis(60), serving)
        .await
        .expect("断开连接必须撤销等待");

    let (mut client, server) = connection().await;
    let serving = tokio::spawn(http::serve_connection(
        server,
        router.clone(),
        http::ListenerKind::S3,
    ));
    let start = tokio::time::Instant::now();
    client.write_all(headers.as_bytes()).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        client.read_to_string(&mut response),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(start.elapsed() >= std::time::Duration::from_millis(100));
    assert!(response.starts_with("HTTP/1.1 503"), "{response}");
    assert!(response.contains("retry-after: 1\r\n"));
    assert!(response.contains("<Code>SlowDown</Code>"));
    serving.await.unwrap();
    // An eager client sends its whole body while both the active permit
    // and the TCP connection remain held. Confirm the queue is occupied,
    // then let the request reach the catalog without touching a drive.
    let (mut client, server) = connection().await;
    let mut serving = Box::pin(http::serve_connection(
        server,
        router,
        http::ListenerKind::S3,
    ));
    let complete = format!(
        "PUT /{bucket}/key HTTP/1.1\r\nHost: test\r\nContent-Length: 1\r\nx-amz-content-sha256: 2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881\r\n\r\nx"
    );
    client.write_all(complete.as_bytes()).await.unwrap();
    assert!(
        timeout(Duration::from_millis(5), &mut serving)
            .await
            .is_err()
    );
    assert!(matches!(limit.acquire_put().now_or_never(), Some(None)));
    drop(active);
    let serving = tokio::spawn(serving);
    let mut response = String::new();
    timeout(Duration::from_secs(6), client.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 404"), "{response}");
    assert!(response.contains("<Code>NoSuchBucket</Code>"));
    serving.await.unwrap();
    std::fs::remove_dir_all(spool).unwrap();
}
