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

    /// Rotate the first gateway for each bounded read-only polling round.
    pub fn polling_attempt(&self, round: usize, budget: Duration) -> Self {
        let mut client = self.clone().with_timeouts(Duration::ZERO, budget);
        let endpoints = &mut client.transport.endpoints;
        let start = round % endpoints.len();
        endpoints.swap(0, start);
        endpoints.truncate(1);
        client
    }

    pub(super) fn retry_request(
        &self,
        method: &str,
        route: &str,
        body: Option<&[u8]>,
        headers: &[(&str, &str)],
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
        loop {
            for (index, endpoint) in self.transport.endpoints.iter().enumerate() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(connection_error("重试预算已耗尽"));
                }
                // A single-pass GET has only one pass. Reserve time for every
                // remaining gateway, sharing any unused time with later ones.
                let budget = if single_attempt && method == "GET" {
                    remaining / (self.transport.endpoints.len() - index) as u32
                } else {
                    remaining
                };
                let result = rt.block_on(async {
                    tokio::time::timeout(
                        budget.min(self.transport.io_timeout),
                        rpc_once(endpoint, method, route, body, headers),
                    )
                    .await
                });
                match result {
                    Ok(Ok(response)) if !matches!(response.status, 429 | 503 | 504) => {
                        return Ok(response);
                    }
                    Ok(Err(error)) if !matches!(error, ClientError::NoLeader(_)) => {
                        return Err(error);
                    }
                    _ => {}
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if single_attempt || remaining.is_zero() {
                return Err(connection_error("重试预算已耗尽"));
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
        return exchange(socket, "localhost", method, path, body, headers).await;
    }
    let socket = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::TcpStream::connect(endpoint),
    )
    .await
    .map_err(connection_error)?
    .map_err(connection_error)?;
    exchange(socket, endpoint, method, path, body, headers).await
}

async fn exchange(
    socket: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    endpoint: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    headers: &[(&str, &str)],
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

#[test]
fn move_polling_preserves_the_original_clients_failover() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    let stalled = TcpListener::bind("127.0.0.1:0").unwrap();
    let healthy = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoints = [
        stalled.local_addr().unwrap().to_string(),
        healthy.local_addr().unwrap().to_string(),
    ];
    let budget = Duration::from_secs(2);
    let client = FdbClient::new(endpoints.clone())
        .unwrap()
        .with_timeouts(Duration::ZERO, budget);
    for round in 0..4 {
        assert_eq!(
            client.polling_attempt(round, budget).transport.endpoints,
            [endpoints[round % 2].clone()]
        );
    }
    let server = std::thread::spawn(move || {
        let (mut socket, _) = healthy.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        for line in BufReader::new(&socket).lines() {
            if line.unwrap().is_empty() {
                break;
            }
        }
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        )
        .unwrap();
    });
    assert_eq!(
        client
            .retry_request("GET", "/status", None, &[])
            .unwrap()
            .status,
        200
    );
    server.join().unwrap();
}

#[test]
fn local_gateway_is_explicit_and_never_fails_over_to_tcp() {
    assert!(FdbClient::new(["unix:/run/tape-rs/ie.sock"]).is_ok());
    assert!(FdbClient::new(["unix:relative"]).is_err());
    assert!(FdbClient::new(["unix:/run/tape-rs/ie.sock", "127.0.0.1:8080"]).is_err());
}
