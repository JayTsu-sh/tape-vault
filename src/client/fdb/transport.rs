//! 有界 HTTP 传输、端点轮换及响应体的资源限制。
use super::*;

// Each attempt owns and closes its connection, including timeout/error paths.
pub(super) struct Connection(pub(super) tokio::task::JoinHandle<()>);
impl Drop for Connection {
    fn drop(&mut self) {
        self.0.abort();
    }
}
pub(super) fn connection_error(error: impl std::fmt::Display) -> ClientError {
    ClientError::NoLeader(format!("FDB 管理连接暂不可用：{error}"))
}
pub(super) fn retry_delay(attempt: u32) -> Duration {
    Duration::from_millis((100_u64 << attempt.min(5)) + u64::from(Uuid::new_v4().as_bytes()[0]))
}

impl FdbClient {
    pub fn new<S: Into<String>>(endpoints: impl IntoIterator<Item = S>) -> Result<Self> {
        let transport = Client::new(endpoints);
        if transport.endpoints.is_empty()
            || transport.endpoints.iter().any(|address| {
                address
                    .parse::<hyper::http::uri::Authority>()
                    .ok()
                    .is_none_or(|a| a.port_u16().is_none())
                    || !address.contains(':')
                    || address.contains('@')
                    || address.chars().any(char::is_whitespace)
            })
        {
            return Err(invalid("FDB 节点地址须为不带路径的 host:port"));
        }
        Ok(Self {
            transport,
            logical_library: None,
        })
    }

    /// Select the owning logical library for native file metadata, reads and new uploads.
    pub fn with_logical_library(mut self, logical: Uuid) -> Result<Self> {
        if logical.is_nil() {
            return Err(invalid("逻辑带库 UUID 不能为零"));
        }
        self.logical_library = Some(logical.to_string());
        Ok(self)
    }

    pub(crate) fn file_logical_scope(&self) -> Option<&str> {
        self.logical_library.as_deref()
    }

    pub fn with_timeouts(mut self, retry: Duration, io: Duration) -> Self {
        self.transport.retry_for = retry;
        self.transport.io_timeout = io;
        self
    }
    pub(super) fn retry_request(
        &self,
        method: &str,
        route: &str,
        body: Option<&[u8]>,
        headers: &[(&str, &str)],
    ) -> Result<Response> {
        self.retry_request_accepting(method, route, body, headers, |_| true)
    }

    /// Try other endpoints when a response does not speak the requested protocol.
    /// Preserve such a response if no endpoint can return an accepted answer.
    pub(super) fn retry_request_accepting(
        &self,
        method: &str,
        route: &str,
        body: Option<&[u8]>,
        headers: &[(&str, &str)],
        accept: impl Fn(&Response) -> bool,
    ) -> Result<Response> {
        self.retry_request_tracking(
            method,
            route,
            body,
            headers,
            accept,
            &std::cell::Cell::new(false),
        )
    }

    pub(super) fn retry_request_tracking(
        &self,
        method: &str,
        route: &str,
        body: Option<&[u8]>,
        headers: &[(&str, &str)],
        accept: impl Fn(&Response) -> bool,
        uncertain: &std::cell::Cell<bool>,
    ) -> Result<Response> {
        let mut scoped_headers;
        let headers = if let Some(logical) = self.file_logical_scope()
            && route.starts_with("/v1/fdb/")
            && !headers
                .iter()
                .any(|(name, _)| *name == "x-tapers-logical-library")
        {
            scoped_headers = headers.to_vec();
            scoped_headers.push(("x-tapers-logical-library", logical));
            &scoped_headers
        } else {
            headers
        };
        // Node requests carry bounded LTFS attributes, unlike small control
        // requests. Keep their existing 8 MiB wire budget end to end.
        let maximum =
            if route.starts_with("/v1/fdb/nodes/") || route.starts_with("/v1/fdb/renames/") {
                8 << 20
            } else if route
                .strip_prefix("/libraries/")
                .and_then(|path| path.split_once('/'))
                .and_then(|(_, path)| path.strip_prefix("admin/logical-libraries"))
                .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
            {
                crate::logical_library::MAX_REQUEST_BYTES
            } else {
                16 * 1024
            };
        if body.is_some_and(|v| v.len() > maximum) {
            return Err(invalid("FDB 请求体超过对应接口上限"));
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        // Zero disables retries, but still permits one bounded RPC attempt.
        let single_attempt = self.transport.retry_for.is_zero();
        let deadline = Instant::now()
            + if single_attempt {
                self.transport.io_timeout
            } else {
                self.transport.retry_for
            };
        let mut attempt = 0;
        let mut unmatched = None;
        let exhausted = || connection_error("重试预算已耗尽");
        loop {
            let mut unmatched_endpoints = 0;
            for endpoint in &self.transport.endpoints {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return unmatched.ok_or_else(exhausted);
                }
                let sent = std::cell::Cell::new(false);
                let result = rt.block_on(async {
                    tokio::time::timeout(
                        remaining.min(self.transport.io_timeout),
                        rpc_once(endpoint, method, route, body, headers, &sent),
                    )
                    .await
                });
                match result {
                    Ok(Ok(response)) if !matches!(response.status, 429 | 503 | 504) => {
                        if accept(&response) {
                            return Ok(response);
                        }
                        unmatched = Some(response);
                        unmatched_endpoints += 1;
                    }
                    Ok(Err(error)) if !matches!(error, ClientError::NoLeader(_)) => {
                        return Err(error);
                    }
                    _ => {
                        if sent.get() {
                            uncertain.set(true);
                        }
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if single_attempt
                || remaining.is_zero()
                || unmatched_endpoints == self.transport.endpoints.len()
            {
                return unmatched.ok_or_else(exhausted);
            }
            std::thread::sleep(retry_delay(attempt).min(remaining));
            attempt = attempt.saturating_add(1);
        }
    }
}
async fn rpc_once(
    endpoint: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    headers: &[(&str, &str)],
    sent: &std::cell::Cell<bool>,
) -> Result<Response> {
    let socket = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::TcpStream::connect(endpoint),
    )
    .await
    .map_err(connection_error)?
    .map_err(connection_error)?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
        .await
        .map_err(connection_error)?;
    let _connection = Connection(tokio::spawn(async move {
        let _ = connection.await;
    }));
    let mut request = hyper::Request::builder()
        .method(method)
        .uri(path)
        .header("host", endpoint);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request
        .body(http_body_util::Full::new(bytes::Bytes::copy_from_slice(
            body.unwrap_or_default(),
        )))
        .map_err(|_| invalid("FDB 管理请求无效"))?;
    sent.set(true);
    let response = sender
        .send_request(request)
        .await
        .map_err(connection_error)?;
    let status = response.status().as_u16();
    if matches!(status, 429 | 503 | 504) {
        return Ok(Response {
            status,
            body: Vec::new(),
        });
    }
    let limit = if path.starts_with("/v1/fdb/attributes/") {
        64 << 20
    } else if path.starts_with("/v1/fdb/nodes/") || path.starts_with("/v1/fdb/renames/") {
        (8 << 20) + 4096
    } else {
        2 << 20
    };
    if response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|v| v > limit as u64)
    {
        return Err(ClientError::Verification("FDB 响应超过对应接口上限".into()));
    }
    let mut incoming = response.into_body();
    let mut bytes = Vec::new();
    while let Some(frame) = incoming.frame().await {
        if let Ok(data) = frame.map_err(connection_error)?.into_data() {
            if data.len() > limit - bytes.len() {
                return Err(ClientError::Verification("FDB 响应超过对应接口上限".into()));
            }
            bytes.extend_from_slice(&data);
        }
    }
    Ok(Response {
        status,
        body: bytes,
    })
}
