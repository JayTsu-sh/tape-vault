//! FDB 文件客户端与 ltfsd 控制接口的共享 HTTP 传输。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::Value;
use sha2::Digest as _;

/// FDB 文件服务客户端；不要求调用方链接 FDB SDK。
pub mod fdb;

#[derive(Debug)]
pub enum ClientError {
    /// 在 `retry_for` 之内没有任何节点在服务。
    NoLeader(String),
    /// 服务端明确拒绝：路径冲突、空间不足、路径非法等。重试无益。
    Rejected {
        status: u16,
        body: String,
    },
    NotFound,
    /// 只创建（`put_new`）：路径已有已提交的当前版本。
    Exists(String),
    /// 请求可能已执行，但没有拿到持久化确认；不得自动重发删除。
    Indeterminate(String),
    /// 读取或落带后的内容与已确认的文件版本不符。
    Verification(String),
    Io(std::io::Error),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::NoLeader(s) => write!(f, "没有可用的 Leader: {}", s),
            ClientError::Rejected { status, body } => {
                write!(f, "服务端拒绝 ({}): {}", status, body)
            }
            ClientError::NotFound => write!(f, "不存在"),
            ClientError::Exists(p) => write!(f, "路径已存在: {}", p),
            ClientError::Indeterminate(s) => write!(f, "结果未定，请核对后再操作: {}", s),
            ClientError::Verification(s) => write!(f, "文件校验失败: {}", s),
            ClientError::Io(e) => write!(f, "I/O: {}", e),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<std::io::Error> for ClientError {
    fn from(e: std::io::Error) -> Self {
        ClientError::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;

/// A backend's real identity domain. FDB inode revisions are not Raft pairs,
/// and native LTFS file UIDs are not execution rounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileVersion {
    Raft {
        round: u64,
        sequence: u64,
    },
    Ltfs {
        volume: uuid::Uuid,
        file_uid: u64,
        generation: u64,
    },
    Fdb {
        namespace: uuid::Uuid,
        inode: uuid::Uuid,
        version: u64,
    },
}

impl std::fmt::Display for FileVersion {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Raft { round, sequence } => write!(output, "{round}.{sequence}"),
            Self::Ltfs {
                volume,
                file_uid,
                generation,
            } => write!(output, "ltfs:{volume}/{file_uid}@{generation}"),
            Self::Fdb {
                namespace,
                inode,
                version,
            } => write!(output, "fdb:{namespace}/{inode}@{version}"),
        }
    }
}

impl PartialOrd for FileVersion {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        match (*self, *other) {
            (
                Self::Raft {
                    round: a,
                    sequence: b,
                },
                Self::Raft {
                    round: c,
                    sequence: d,
                },
            ) => Some((a, b).cmp(&(c, d))),
            (
                Self::Ltfs {
                    volume: a,
                    file_uid: b,
                    generation: c,
                },
                Self::Ltfs {
                    volume: d,
                    file_uid: e,
                    generation: f,
                },
            ) if a == d && b == e => Some(c.cmp(&f)),
            (
                Self::Fdb {
                    namespace: a,
                    inode: b,
                    version: c,
                },
                Self::Fdb {
                    namespace: d,
                    inode: e,
                    version: f,
                },
            ) if a == d && b == e => Some(c.cmp(&f)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStat {
    pub length: u64,
    /// 原内容来源的索引代数；纯逻辑目录没有物理卷代数。
    pub generation: Option<u64>,
    /// 回答这次查询的执行轮次；纯元数据或原生 LTFS 查询没有执行轮次。
    pub round: Option<u64>,
    /// 所在磁带的条码
    pub barcode: String,
    /// 服务端写带时算出的内容 sha256（十六进制小写）
    pub sha256: String,
    /// 后端版本身份，与回答查询的执行轮次分别记录。
    pub version: FileVersion,
    /// 索引 modify_time/xattrs；未登记的属性为 null。
    pub metadata: Value,
}

/// 路径的状态（`stat_path`）。`state` 为 `committed`、`uploading` 或 `staged`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathStat {
    pub state: String,
    /// committed 时是文件长度；在途时是已接收的长度
    pub length: u64,
    /// 已提交的当前版本。在途的新版本落带之前，读到的是它
    pub current: Option<FileStat>,
}

/// 目录的一个直接子项（`list_dir`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirItem {
    /// 本次列举捕获的节点身份与版本；列表未提供时为 None。
    pub version: Option<FileVersion>,
    pub name: String,
    pub is_dir: bool,
    /// 尚未确定链接类型时为 None，调用方可点查确认。
    pub is_symlink: Option<bool>,
    /// 文件：`committed`、`uploading` 或 `staged`；目录为空串
    pub state: String,
    pub committed_length: Option<u64>,
    pub staged_length: Option<u64>,
}

/// 请求内容：内存里的一段，或本地文件（发送时再读，重发时从头读）。
#[derive(Clone)]
enum Body<'a> {
    Mem(&'a [u8]),
    OpenedFile(&'a std::fs::File, u64),
}

impl Body<'_> {
    fn len(&self) -> u64 {
        match self {
            Body::Mem(b) => b.len() as u64,
            Body::OpenedFile(_, n) => *n,
        }
    }

    fn send(&self, conn: &mut TcpStream) -> std::io::Result<()> {
        let (file, length) = match self {
            Body::Mem(bytes) => return conn.write_all(bytes),
            Body::OpenedFile(file, length) => {
                let mut copy = file.try_clone()?;
                std::io::Seek::rewind(&mut copy)?;
                (copy, *length)
            }
        };
        let copied = std::io::copy(
            &mut std::io::BufReader::with_capacity(1 << 20, file).take(length),
            conn,
        )?;
        if copied != length {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "本地文件在上传途中变短了",
            ));
        }
        Ok(())
    }
}

/// 本地文件的 sha256（十六进制小写）。
pub fn sha256_file(p: &std::path::Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let mut f = std::fs::File::open(p)?;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{:02x}", b)).collect())
}

struct Response {
    status: u16,
    body: Vec<u8>,
}

impl Response {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

#[derive(Clone)]
pub struct Client {
    endpoints: Vec<String>,
    library: Option<String>,
    /// 上次成功服务的节点，优先尝试
    leader: Option<String>,
    /// 没有 Leader 或结果未定时，最多坚持多久
    pub retry_for: Duration,
    pub io_timeout: Duration,
}

impl Client {
    /// `endpoints` 是全部节点的客户端接口地址，形如 `10.131.9.71:7401`。
    pub fn new<S: Into<String>>(endpoints: impl IntoIterator<Item = S>) -> Self {
        Self {
            endpoints: endpoints.into_iter().map(Into::into).collect(),
            library: None,
            leader: None,
            retry_for: Duration::from_secs(60),
            io_timeout: Duration::from_secs(600),
        }
    }

    /// 固定控制和管理请求的真实带库序列号。
    pub fn with_library(mut self, serial: impl Into<String>) -> Result<Self> {
        let serial = serial.into();
        if serial.is_empty() || serial.trim() != serial || serial.chars().any(char::is_control) {
            return Err(ClientError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "带库序列号不能为空、含首尾空白或控制字符",
            )));
        }
        self.library = Some(serial);
        self.leader = None;
        Ok(self)
    }

    /// 出错时第一项说明请求是否可能已经到达服务端：连接都没建立起来则为 false。
    fn request(
        &self,
        addr: &str,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> std::result::Result<Response, (bool, std::io::Error)> {
        self.request_with(addr, method, path, body.map(Body::Mem), &[], None)
    }

    /// `sink` 给出时，200 响应的内容直接写进它，`Response::body` 为空。
    fn request_with<'w>(
        &self,
        addr: &str,
        method: &str,
        path: &str,
        body: Option<Body<'_>>,
        headers: &[(&str, &str)],
        sink: Option<&mut (dyn Write + 'w)>,
    ) -> std::result::Result<Response, (bool, std::io::Error)> {
        let (authority, prefix) = addr.split_once('/').map_or((addr, ""), |(a, p)| (a, p));
        let data_path = encode_path(path);
        let route = match &self.library {
            Some(serial) => format!("/libraries/{}{}", encode_query(serial), data_path),
            None if !prefix.is_empty() => format!("/{prefix}{}", data_path),
            None => data_path,
        };
        let sock = authority
            .to_socket_addrs()
            .map_err(|e| (false, e))?
            .next()
            .ok_or_else(|| (false, std::io::Error::other("地址无法解析")))?;
        let conn =
            TcpStream::connect_timeout(&sock, Duration::from_secs(3)).map_err(|e| (false, e))?;
        self.exchange(conn, authority, method, &route, body, headers, sink)
            .map_err(|e| (true, e))
    }

    #[allow(clippy::too_many_arguments)]
    fn exchange<'w>(
        &self,
        mut conn: TcpStream,
        addr: &str,
        method: &str,
        path: &str,
        body: Option<Body<'_>>,
        headers: &[(&str, &str)],
        sink: Option<&mut (dyn Write + 'w)>,
    ) -> std::io::Result<Response> {
        conn.set_read_timeout(Some(self.io_timeout))?;
        conn.set_write_timeout(Some(self.io_timeout))?;
        let _ = conn.set_nodelay(true);
        write!(
            conn,
            "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
            method, path, addr
        )?;
        for (k, v) in headers {
            write!(conn, "{}: {}\r\n", k, v)?;
        }
        // 大的内容先问一声：服务端准入成功才回 100，被拒绝就直接给最终结论，内容不必发
        let ask_first = body.as_ref().is_some_and(|b| b.len() >= 64 * 1024);
        if let Some(b) = &body {
            write!(conn, "Content-Length: {}\r\n", b.len())?;
        }
        if ask_first {
            conn.write_all(b"Expect: 100-continue\r\n")?;
        }
        conn.write_all(b"\r\n")?;
        if let (Some(b), false) = (&body, ask_first) {
            b.send(&mut conn)?;
        }
        let mut reader = BufReader::new(conn.try_clone()?);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if ask_first && line.split_whitespace().nth(1) == Some("100") {
            // 跳过 100 响应的空行，发内容，再读最终响应
            let mut blank = String::new();
            reader.read_line(&mut blank)?;
            if let Some(b) = &body {
                b.send(&mut conn)?;
            }
            line.clear();
            reader.read_line(&mut line)?;
        }
        let status: u16 = line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "连接在响应之前关闭")
            })?;
        let mut len: Option<usize> = None;
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h)? == 0 || h == "\r\n" || h == "\n" {
                break;
            }
            if let Some((k, v)) = h.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                len = v.trim().parse().ok();
            }
        }
        if let (Some(w), 200) = (sink, status) {
            match len {
                Some(n) => {
                    let copied = std::io::copy(&mut (&mut reader).take(n as u64), w)?;
                    if copied != n as u64 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "内容没有传完",
                        ));
                    }
                }
                None => {
                    std::io::copy(&mut reader, w)?;
                }
            }
            return Ok(Response {
                status,
                body: Vec::new(),
            });
        }
        let mut body = Vec::new();
        match len {
            Some(n) => {
                body.resize(n, 0);
                reader.read_exact(&mut body)?;
            }
            None => {
                reader.read_to_end(&mut body)?;
            }
        }
        Ok(Response { status, body })
    }

    /// 向 Leader 发一次请求。503 时跟随提示或换节点，直到 `retry_for` 用完。
    /// 传输层错误原样返回，由调用方决定含义（对上传来说它意味着结果未定）。
    fn request_leader(
        &mut self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<Response> {
        self.request_leader_with(method, path, body.map(Body::Mem), &[], None)
    }

    fn request_leader_with<'w>(
        &mut self,
        method: &str,
        path: &str,
        body: Option<Body<'_>>,
        headers: &[(&str, &str)],
        mut sink: Option<&mut (dyn Write + 'w)>,
    ) -> Result<Response> {
        let deadline = Instant::now() + self.retry_for;
        let mut last = String::from("尚未尝试");
        loop {
            let mut order: Vec<String> = self.leader.iter().cloned().collect();
            order.extend(
                self.endpoints
                    .iter()
                    .filter(|e| Some(*e) != self.leader.as_ref())
                    .cloned(),
            );
            let mut i = 0;
            while i < order.len() {
                let addr = order[i].clone();
                i += 1;
                match self.request_with(
                    &addr,
                    method,
                    path,
                    body.clone(),
                    headers,
                    sink.as_deref_mut(),
                ) {
                    Ok(r) if r.status == 503 => {
                        let j = r.json();
                        last = format!(
                            "{} 不在服务: {}",
                            addr,
                            j.get("detail").and_then(Value::as_str).unwrap_or("")
                        );
                        if let Some(url) = j.get("leader_url").and_then(Value::as_str) {
                            let hint = url.trim_start_matches("http://").to_string();
                            if !order[..i].contains(&hint) && !order[i..].contains(&hint) {
                                order.insert(i, hint);
                            }
                        }
                        if self.leader.as_deref() == Some(addr.as_str()) {
                            self.leader = None;
                        }
                    }
                    Ok(r) => {
                        self.leader = Some(addr);
                        return Ok(r);
                    }
                    Err((sent, e)) => {
                        if self.leader.as_deref() == Some(addr.as_str()) {
                            self.leader = None;
                        }
                        // 有副作用的请求（包括无内容的 DELETE）一旦可能已到达服务端，
                        // 不能换个节点悄悄重发，交给调用方按“结果未定”处理。
                        if sent && (body.is_some() || !matches!(method, "GET" | "HEAD")) {
                            return Err(ClientError::Io(e));
                        }
                        // 内容可能已经写了一部分进 sink：不能在别的节点上接着写，交给调用方从头再来
                        if sent && sink.is_some() {
                            return Err(ClientError::Io(e));
                        }
                        last = format!("{}: {}", addr, e);
                    }
                }
            }
            if Instant::now() >= deadline {
                return Err(ClientError::NoLeader(last));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    // ---------- 管理 ----------

    /// 读取当前带库的集群管理资源。调用方传入 `/admin/...` 路径。
    pub fn admin_get(&mut self, route: &str) -> Result<Value> {
        if !route.starts_with("/admin/") {
            return Err(ClientError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "管理查询路径必须以 /admin/ 开始",
            )));
        }
        let r = self.request_leader("GET", route, None)?;
        match r.status {
            200 => Ok(r.json()),
            s => Err(ClientError::Rejected {
                status: s,
                body: String::from_utf8_lossy(&r.body).into_owned(),
            }),
        }
    }

    /// 向一个明确物理节点直接读取空目录屏障；不跟随 Leader，也不自动重试。
    pub fn native_library_barrier(&self, challenge: uuid::Uuid) -> Result<Value> {
        let invalid = || {
            ClientError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "屏障查询须指定一个物理IP:port端点、--library、非nil challenge",
            ))
        };
        let serial = self.library.as_deref().ok_or_else(invalid)?;
        if self.endpoints.len() != 1
            || challenge.is_nil()
            || self.endpoints[0].parse::<std::net::SocketAddr>().is_err()
        {
            return Err(invalid());
        }
        let endpoint = &self.endpoints[0];
        let reply = self
            .request(
                endpoint,
                "GET",
                &format!("/admin/catalog/current/native-barrier?challenge={challenge}"),
                None,
            )
            .map_err(|(_, error)| ClientError::Io(error))?;
        if reply.status != 200 {
            return Err(ClientError::Rejected {
                status: reply.status,
                body: String::from_utf8_lossy(&reply.body).into_owned(),
            });
        }
        let value = reply.json();
        let id = value["node_id"]
            .as_u64()
            .filter(|id| (1..=255).contains(id));
        if value["version"] != 1
            || value["library_serial"] != serial
            || value["challenge"] != challenge.to_string()
            || id.is_none_or(|id| {
                value["members"][id.to_string()].as_str() != Some(endpoint.as_str())
            })
        {
            return Err(ClientError::Verification(
                "屏障响应来源与指定节点、带库或challenge不符".into(),
            ));
        }
        Ok(value)
    }

    /// 提交显式管理命令。响应丢失后由调用方核对持久结果。
    pub fn admin_request(&mut self, method: &str, route: &str, body: Value) -> Result<Value> {
        if !route.starts_with("/admin/") || !matches!(method, "POST" | "PATCH" | "DELETE") {
            return Err(ClientError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "管理写入需要 /admin/ 路径及 POST、PATCH 或 DELETE",
            )));
        }
        let bytes = serde_json::to_vec(&body).map_err(|e| {
            ClientError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
        })?;
        // 即使请求体为空，写请求一旦可能抵达服务端，也不能跨节点自动重发。
        let r = self.request_leader(method, route, Some(&bytes))?;
        match r.status {
            200 | 202 => Ok(r.json()),
            s => Err(ClientError::Rejected {
                status: s,
                body: String::from_utf8_lossy(&r.body).into_owned(),
            }),
        }
    }

    /// 列出同一集群内的全部带库，不受当前选库影响。
    pub fn libraries(&mut self) -> Result<Value> {
        let selected = self.library.take();
        let leader = self.leader.take();
        let result = self.admin_get("/admin/libraries");
        self.library = selected;
        self.leader = leader;
        result
    }

    /// 跨节点只读发现尚未纳管的候选物理带库，不受当前选库影响。
    pub fn discover_libraries(&mut self) -> Result<Value> {
        let selected = self.library.take();
        let leader = self.leader.take();
        let result = self.admin_get("/admin/libraries/discover");
        self.library = selected;
        self.leader = leader;
        let value = result?;
        if !value["candidates"].is_array() || !value["node_errors"].is_array() {
            return Err(ClientError::Verification(
                "带库发现响应缺少 candidates 或 node_errors 数组".into(),
            ));
        }
        Ok(value)
    }

    /// 某个节点的自述（不跟随 Leader）。
    pub fn node_status(&self, addr: &str) -> Result<Value> {
        // /cluster 是物理节点发现入口，不能加库或池前缀。
        let mut discovery = self.clone();
        discovery.library = None;
        let authority = addr
            .split_once('/')
            .map_or(addr, |(authority, _)| authority);
        let response = discovery
            .request(authority, "GET", "/cluster", None)
            .map_err(|(_, e)| e)?;
        if response.status != 200 {
            return Err(ClientError::Rejected {
                status: response.status,
                body: String::from_utf8_lossy(&response.body).into_owned(),
            });
        }
        serde_json::from_slice(&response.body)
            .ok()
            .filter(|value: &Value| {
                value.is_object() && value["id"].as_u64().is_some_and(|id| id > 0)
            })
            .ok_or_else(|| ClientError::Verification("节点状态不是有效的 JSON 对象".into()))
    }
}

pub(crate) fn encode_query(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for b in v.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            other => out.push_str(&format!("%{:02X}", other)),
        }
    }
    out
}

fn encode_path(path: &str) -> String {
    let (p, q) = path
        .split_once('?')
        .map(|(p, q)| (p, Some(q)))
        .unwrap_or((path, None));
    let mut out = String::with_capacity(p.len());
    for b in p.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            other => out.push_str(&format!("%{:02X}", other)),
        }
    }
    if let Some(q) = q {
        out.push('?');
        out.push_str(q);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn file_versions_keep_backend_domains_and_fdb_inode_scope_distinct() {
        let namespace = uuid::Uuid::new_v4();
        let inode = uuid::Uuid::new_v4();
        let raft = FileVersion::Raft {
            round: 7,
            sequence: 12,
        };
        let ltfs = FileVersion::Ltfs {
            volume: namespace,
            file_uid: 7,
            generation: 12,
        };
        let fdb = FileVersion::Fdb {
            namespace,
            inode,
            version: 12,
        };
        assert_ne!(raft, ltfs);
        assert_ne!(raft, fdb);
        assert_ne!(ltfs, fdb);
        assert_ne!(
            fdb,
            FileVersion::Fdb {
                namespace: uuid::Uuid::new_v4(),
                inode,
                version: 12
            }
        );
        assert_ne!(
            fdb,
            FileVersion::Fdb {
                namespace,
                inode: uuid::Uuid::new_v4(),
                version: 12
            }
        );
        assert_eq!(raft.to_string(), "7.12");
        assert_eq!(ltfs.to_string(), format!("ltfs:{namespace}/7@12"));
        assert_eq!(fdb.to_string(), format!("fdb:{namespace}/{inode}@12"));
        assert_eq!(raft.partial_cmp(&ltfs), None);
        assert!(
            FileVersion::Raft {
                round: 8,
                sequence: 1
            } > raft
        );
        assert!(
            FileVersion::Fdb {
                namespace,
                inode,
                version: 13
            } > fdb
        );
        assert_eq!(
            fdb.partial_cmp(&FileVersion::Fdb {
                namespace: uuid::Uuid::new_v4(),
                inode,
                version: 13
            }),
            None
        );
        assert_eq!(
            ltfs.partial_cmp(&FileVersion::Ltfs {
                volume: namespace,
                file_uid: 8,
                generation: 13
            }),
            None
        );
        assert_eq!(
            ltfs.partial_cmp(&FileVersion::Ltfs {
                volume: uuid::Uuid::new_v4(),
                file_uid: 7,
                generation: 13
            }),
            None
        );
    }

    #[test]
    fn management_queries_keep_library_scope_except_global_library_list() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = Client::new([listener.local_addr().unwrap().to_string()])
            .with_library("SERIAL_B")
            .unwrap();
        let server = std::thread::spawn(move || {
            for expected in [
                "/libraries/SERIAL_B/admin/tapes",
                "/admin/libraries",
                "/libraries/SERIAL_B/admin/drives",
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line, format!("GET {expected} HTTP/1.1\r\n"));
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                }
                let body = r#"{"ok":true}"#;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        assert_eq!(client.admin_get("/admin/tapes").unwrap()["ok"], true);
        assert_eq!(client.libraries().unwrap()["ok"], true);
        assert_eq!(client.admin_get("/admin/drives").unwrap()["ok"], true);
        server.join().unwrap();
    }

    #[test]
    fn management_write_with_lost_response_is_not_replayed() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let second = TcpListener::bind("127.0.0.1:0").unwrap();
        second.set_nonblocking(true).unwrap();
        let mut client = Client::new([
            first.local_addr().unwrap().to_string(),
            second.local_addr().unwrap().to_string(),
        ]);
        client.retry_for = Duration::ZERO;
        let server = std::thread::spawn(move || {
            let (stream, _) = first.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, "POST /admin/catalog/current/quiesce HTTP/1.1\r\n");
            let mut length = 0;
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            assert_eq!(body, b"{}");
            drop(reader);
            let _ = stream.shutdown(std::net::Shutdown::Both);
            assert!(second.accept().is_err(), "结果未定的写入不得重发");
        });
        assert!(matches!(
            client.admin_request(
                "POST",
                "/admin/catalog/current/quiesce",
                serde_json::json!({})
            ),
            Err(ClientError::Io(_))
        ));
        server.join().unwrap();
    }

    #[test]
    fn native_barrier_client_requires_exact_scope_and_never_follows_leader() {
        use std::net::TcpListener;
        let challenge = uuid::Uuid::new_v4();
        for c in [
            Client::new(["127.0.0.1:1"]),
            Client::new(["127.0.0.1:1", "127.0.0.1:2"])
                .with_library("B")
                .unwrap(),
        ] {
            assert!(matches!(
                c.native_library_barrier(challenge),
                Err(ClientError::Io(_))
            ));
        }
        for case in 0..5 {
            let socket = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = socket.local_addr().unwrap().to_string();
            let target = TcpListener::bind("127.0.0.1:0").unwrap();
            target.set_nonblocking(true).unwrap();
            let other = target.local_addr().unwrap().to_string();
            let endpoint = addr.clone();
            let server = std::thread::spawn(move || {
                let (mut conn, _) = socket.accept().unwrap();
                let mut line = String::new();
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                reader.read_line(&mut line).unwrap();
                assert_eq!(
                    line,
                    format!(
                        "GET /libraries/B/admin/catalog/current/native-barrier?challenge={challenge} HTTP/1.1\r\n"
                    )
                );
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header == "\r\n" {
                        break;
                    }
                }
                let mut body = serde_json::json!({"version":1,"node_id":2,"library_serial":"B","challenge":challenge.to_string(),"members":{"2":endpoint}});
                match case {
                    1 => body["library_serial"] = serde_json::json!("A"),
                    2 => body["challenge"] = serde_json::json!(uuid::Uuid::new_v4().to_string()),
                    3 => body["members"]["2"] = serde_json::json!(other),
                    _ => {}
                }
                let code = if case == 4 { 503 } else { 200 };
                if case == 4 {
                    body = serde_json::json!({"leader":other});
                }
                let body = body.to_string();
                write!(conn,"HTTP/1.1 {code} Result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
            });
            let c = Client::new([addr]).with_library("B").unwrap();
            let result = c.native_library_barrier(challenge);
            if case == 0 {
                assert!(result.is_ok())
            } else {
                assert!(result.is_err())
            }
            server.join().unwrap();
            assert_eq!(
                target.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }
}
