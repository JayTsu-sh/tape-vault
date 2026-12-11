//! Provides an ephemeral TCP listener and drives the router until the fixture drops.
use std::io::{Read, Write};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

pub(super) struct TestHttpServer {
    pub(super) address: String,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TestHttpServer {
    pub(super) fn start(router: axum::Router) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        Self::start_on(listener, router)
    }

    pub(super) fn start_on(listener: std::net::TcpListener, router: axum::Router) -> Self {
        let address = listener.local_addr().unwrap().to_string();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let finished = stop.clone();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                while !finished.load(Ordering::SeqCst) {
                    if let Ok(Ok((stream, _))) =
                        tokio::time::timeout(Duration::from_millis(100), listener.accept()).await
                    {
                        let router = router.clone();
                        tokio::spawn(async move {
                            hyper::server::conn::http1::Builder::new()
                                .serve_connection(
                                    hyper_util::rt::TokioIo::new(stream),
                                    hyper_util::service::TowerToHyperService::new(router),
                                )
                                .await
                                .unwrap_or_else(|error| {
                                    // SSE clients may disconnect, and a range reader
                                    // can reject the final chunk after headers were sent.
                                    assert!(
                                        error.is_incomplete_message()
                                            || error.is_closed()
                                            || (error.is_user()
                                                && error.to_string()
                                                    == "error from user's Body stream"),
                                        "{error}"
                                    );
                                });
                        });
                    }
                }
            });
        });
        Self {
            address,
            stop,
            thread: Some(thread),
        }
    }

    pub(super) fn request(
        &self,
        method: &str,
        path: &str,
        extra: Option<&str>,
    ) -> (u16, String, Vec<u8>) {
        self.request_body(method, path, extra, &[])
    }
    pub(super) fn request_body(
        &self,
        method: &str,
        path: &str,
        extra: Option<&str>,
        body: &[u8],
    ) -> (u16, String, Vec<u8>) {
        let (code, headers, bytes) = self.request_body_raw_headers(method, path, extra, body);
        (code, headers.to_ascii_lowercase(), bytes)
    }

    pub(super) fn request_body_raw_headers(
        &self,
        method: &str,
        path: &str,
        extra: Option<&str>,
        body: &[u8],
    ) -> (u16, String, Vec<u8>) {
        self.request_body_with_timeout(method, path, extra, body, Duration::from_secs(15))
    }

    pub(super) fn request_body_with_timeout(
        &self,
        method: &str,
        path: &str,
        extra: Option<&str>,
        body: &[u8],
        timeout: Duration,
    ) -> (u16, String, Vec<u8>) {
        let mut stream = std::net::TcpStream::connect(&self.address).unwrap();
        stream.set_read_timeout(Some(timeout)).unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n{}\r\n",
            extra.unwrap_or("")
        )
        .unwrap();
        stream.write_all(body).unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).unwrap();
        let split = bytes
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap();
        let headers = String::from_utf8(bytes[..split].to_vec()).unwrap();
        let code = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        (code, headers, bytes[split + 4..].to_vec())
    }
}

impl Drop for TestHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.take().unwrap().join().unwrap();
    }
}
