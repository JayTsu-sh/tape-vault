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

// Only a structured refusal from the writer router proves the operation
// never reached dispatch. A generic 503 may hide a committed mutation.
fn writer_not_dispatched(response: &Response) -> bool {
    if response.status != 503 {
        return false;
    }
    let value = response.json();
    value["error"] == "writer_route_unavailable" && value["dispatched"] == false
}

fn is_rescan_submission(method: &str, path: &str) -> bool {
    method == "POST"
        && path
            .strip_prefix("/libraries/")
            .and_then(|path| path.split_once('/'))
            .is_some_and(|(_, tail)| tail == "admin/library/rescan")
}

impl FdbClient {
    pub fn new<S: Into<String>>(endpoints: impl IntoIterator<Item = S>) -> Result<Self> {
        let transport = Client::new(endpoints);
        if let [endpoint] = transport.endpoints.as_slice()
            && let Some(path) = endpoint.strip_prefix("unix:")
            && std::path::Path::new(path).is_absolute()
            && !path.contains('\0')
        {
            return Ok(Self {
                transport,
                logical_library: None,
            });
        }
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

    /// Discover the domain only on a local root-owned gateway. Checkpoints
    /// still carry and validate their original domain on every retry.
    pub fn local_ie_domain(&self) -> Result<Uuid> {
        if !matches!(self.transport.endpoints.as_slice(),[endpoint] if endpoint.starts_with("unix:/"))
        {
            return Err(invalid("管理域发现仅支持本机共享 I/E socket"));
        }
        let reply = self.retry_request("GET", "/admin/shared-ie/domain", None, &[])?;
        if reply.status != 200 {
            return Err(rejected(reply));
        }
        serde_json::from_value::<Uuid>(reply.json()["management_domain"].clone())
            .ok()
            .filter(|id| !id.is_nil())
            .ok_or_else(|| invalid("共享 I/E 管理域无效"))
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
    /// Rotate the first gateway between read-only polls. Bound the entire round,
    /// including failover, by the remaining caller budget.
    pub fn polling_round(&self, round: usize, budget: Duration) -> Self {
        let mut client = self
            .clone()
            .with_timeouts(Duration::ZERO, budget.min(Duration::from_secs(3)));
        let endpoints = &mut client.transport.endpoints;
        let first = round % endpoints.len();
        endpoints.rotate_left(first);
        client
    }

    fn single_gateway(&self) -> Self {
        let mut once = self.clone();
        once.transport.endpoints.truncate(1);
        once.transport.retry_for = Duration::ZERO;
        once.transport.io_timeout = if self.transport.retry_for.is_zero() {
            self.transport.io_timeout
        } else {
            self.transport.io_timeout.min(self.transport.retry_for)
        };
        once
    }

    // A proxy may lose a receipt after the original operation was accepted.
    pub(super) fn shared_ie_mutation(
        &self,
        route: &str,
        body: Option<&[u8]>,
        expected: u16,
        original: &str,
    ) -> Result<Response> {
        let result = self.single_gateway().retry_request(
            "POST",
            route,
            body,
            &[("content-type", "application/json")],
        );
        let detail = match result {
            Ok(reply)
                if reply.status == expected
                    || ((400..500).contains(&reply.status) && reply.status != 408) =>
            {
                return Ok(reply);
            }
            Ok(reply) => format!("HTTP {}", reply.status),
            Err(ClientError::Io(err)) if err.kind() == std::io::ErrorKind::InvalidInput => {
                return Err(ClientError::Io(err));
            }
            Err(err) => err.to_string(),
        };
        Err(ClientError::Indeterminate(format!(
            "{original} 未取得可靠回执（{detail}），请查询原操作"
        )))
    }

    // A second prepare can select another cartridge if the first RPC never arrived.
    pub(super) fn shared_ie_proof(
        &self,
        base: &str,
        recover: bool,
        body: &[u8],
    ) -> Result<Response> {
        let headers = &[("content-type", "application/json")];
        if recover {
            let reply =
                self.retry_request("POST", &format!("{base}/recover"), Some(body), headers)?;
            if matches!(reply.status, 404 | 405 | 409) {
                return Err(invalid(
                    "无法恢复原介质绑定，请保留原请求文件，先核实原请求状态和现场介质，再决定是否另建请求文件",
                ));
            }
            return Ok(reply);
        }
        self.single_gateway()
            .retry_request("POST", &format!("{base}/prepare"), Some(body), headers)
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
        self.retry_request_tracking(method, route, body, headers, accept, |_| false, || Ok(()))
    }

    // After possible dispatch, look up the original identity and let the
    // caller verify the complete response against the submitted fields.
    pub(super) fn catalog_write(
        &self,
        method: &str,
        route: &str,
        body: &[u8],
        headers: &[(&str, &str)],
        receipt: &str,
    ) -> Result<Response> {
        let unknown =
            || ClientError::Indeterminate(format!("目录变更结果未定，请查询原记录 {receipt}"));
        match self.retry_request_tracking(
            method,
            route,
            Some(body),
            headers,
            |_| true,
            writer_not_dispatched,
            || Err(unknown()),
        ) {
            Ok(response)
                if writer_not_dispatched(&response)
                    || response.status < 500 && response.status != 408 =>
            {
                return Ok(response);
            }
            Err(error) if !matches!(error, ClientError::Indeterminate(_)) => return Err(error),
            _ => {}
        }
        match self.retry_request("GET", receipt, None, headers) {
            Ok(response) if response.status == 200 => Ok(response),
            _ => Err(unknown()),
        }
    }

    // Saved mutations use the status route after any uncertain dispatch.
    pub(super) fn writer_request(
        &self,
        method: &str,
        route: &str,
        body: Option<&[u8]>,
        headers: &[(&str, &str)],
    ) -> Result<Response> {
        let unknown = || ClientError::Indeterminate("变更结果未定，请查询原操作".into());
        let response = self.retry_request_tracking(
            method,
            route,
            body,
            headers,
            |_| true,
            writer_not_dispatched,
            || Err(unknown()),
        )?;
        if response.status == 408 || response.status >= 500 && response.status != 503 {
            return Err(unknown());
        }
        Ok(response)
    }

    pub(super) fn retry_request_tracking(
        &self,
        method: &str,
        route: &str,
        body: Option<&[u8]>,
        headers: &[(&str, &str)],
        accept: impl Fn(&Response) -> bool,
        retain_transient: impl Fn(&Response) -> bool,
        after_send_failure: impl Fn() -> Result<()>,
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
        let mut transient = None;
        let exhausted = || connection_error("重试预算已耗尽");
        let rescan_submission = is_rescan_submission(method, route);
        let mut metadata_only_endpoints = std::collections::HashSet::new();
        loop {
            let mut unmatched_endpoints = 0;
            for endpoint in &self.transport.endpoints {
                if metadata_only_endpoints.contains(endpoint.as_str()) {
                    continue;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return transient.or(unmatched).ok_or_else(exhausted);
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
                    // The rescan admission transaction refused to enqueue the task.
                    Ok(Ok(response))
                        if rescan_submission
                            && response.status == 429
                            && response.json()["error"] == "queue_full" =>
                    {
                        return Ok(response);
                    }
                    Ok(Ok(response)) if !matches!(response.status, 429 | 503 | 504) => {
                        if accept(&response) {
                            return Ok(response);
                        }
                        unmatched = Some(response);
                        unmatched_endpoints += 1;
                    }
                    Ok(Ok(response))
                        if writer_not_dispatched(&response)
                            && response.json()["reason"] == "metadata_only" =>
                    {
                        metadata_only_endpoints.insert(endpoint.as_str());
                        if self
                            .transport
                            .endpoints
                            .iter()
                            .all(|endpoint| metadata_only_endpoints.contains(endpoint.as_str()))
                        {
                            return Ok(response);
                        }
                        // Preserve an explicit refusal even with a zero retry budget.
                        if transient.is_none() {
                            transient = Some(response);
                        }
                    }
                    Ok(Ok(response)) if retain_transient(&response) => {
                        transient = Some(response);
                    }
                    Ok(Err(error)) if !matches!(error, ClientError::NoLeader(_)) => {
                        // A rejected response body says nothing about execution.
                        if sent.get() {
                            after_send_failure()?;
                        }
                        return Err(error);
                    }
                    _ => {
                        if sent.get() {
                            after_send_failure()?;
                        }
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if single_attempt
                || remaining.is_zero()
                || unmatched_endpoints
                    == self
                        .transport
                        .endpoints
                        .iter()
                        .filter(|endpoint| !metadata_only_endpoints.contains(endpoint.as_str()))
                        .count()
            {
                return transient.or(unmatched).ok_or_else(exhausted);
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
    if let Some(file) = endpoint
        .strip_prefix("unix:")
        .filter(|path| path.starts_with('/'))
    {
        let socket = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::net::UnixStream::connect(file),
        )
        .await
        .map_err(connection_error)?
        .map_err(connection_error)?;
        if socket.peer_cred().map_err(connection_error)?.uid() != 0 {
            return Err(invalid("共享 I/E 服务端必须由 root 运行"));
        }
        return exchange(socket, "localhost", method, path, body, headers, sent).await;
    }
    let socket = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::TcpStream::connect(endpoint),
    )
    .await
    .map_err(connection_error)?
    .map_err(connection_error)?;
    exchange(socket, endpoint, method, path, body, headers, sent).await
}

async fn exchange(
    socket: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    endpoint: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    headers: &[(&str, &str)],
    sent: &std::cell::Cell<bool>,
) -> Result<Response> {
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
    let discovery_unavailable = status == 503 && path == "/admin/libraries/discover";
    let transient_onboard = status == 503
        && (path == "/admin/libraries/discover"
            || path.starts_with("/admin/libraries/") && path.ends_with("/onboarding"));
    let writer_unavailable = status == 503
        && matches!(method, "POST" | "DELETE" | "PUT" | "PATCH")
        && (path.starts_with("/v1/fdb/nodes/")
            || path.starts_with("/v1/fdb/renames/")
            || path.starts_with("/libraries/") && path.contains("/admin/"));
    let rescan_limit = status == 429 && is_rescan_submission(method, path);
    if matches!(status, 429 | 503 | 504)
        && !transient_onboard
        && !writer_unavailable
        && !rescan_limit
    {
        return Ok(Response {
            status,
            body: Vec::new(),
        });
    }
    let limit = if transient_onboard || writer_unavailable || rescan_limit {
        16 << 10
    } else if path.starts_with("/v1/fdb/attributes/") {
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
        if discovery_unavailable {
            return Ok(Response {
                status,
                body: Vec::new(),
            });
        }
        return Err(ClientError::Verification("FDB 响应超过对应接口上限".into()));
    }
    let mut incoming = response.into_body();
    let mut bytes = Vec::new();
    while let Some(frame) = incoming.frame().await {
        if let Ok(data) = frame.map_err(connection_error)?.into_data() {
            if data.len() > limit - bytes.len() {
                if discovery_unavailable {
                    return Ok(Response {
                        status,
                        body: Vec::new(),
                    });
                }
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

#[test]
fn local_gateway_is_explicit_and_never_fails_over_to_tcp() {
    assert!(FdbClient::new(["unix:/run/tape-rs/ie.sock"]).is_ok());
    assert!(FdbClient::new(["unix:relative"]).is_err());
    assert!(FdbClient::new(["unix:/run/tape-rs/ie.sock", "127.0.0.1:8080"]).is_err());
}
