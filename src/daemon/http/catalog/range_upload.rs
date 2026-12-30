//! Explicit concurrent range upload sessions.

use super::*;
use crate::daemon::executor::write_queue::UploadWindow;
use bytes::Bytes;
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use std::{collections::VecDeque, io, sync::Mutex, time::Duration};
use tokio::sync::{mpsc, watch};

const MAX_PARTS: usize = crate::managed_catalog::MAX_RANGE_PARTS;
use crate::managed_catalog::OriginalRangePart as Part;
const SESSION_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_FRAME: usize = 512 << 10;

type PartSender = mpsc::Sender<Option<Bytes>>;

struct Session {
    parts: Vec<Part>,
    lanes: Arc<Mutex<Vec<Lane>>>,
    stop: watch::Sender<bool>,
    window: Option<UploadWindow>,
    durable_prefix: u64,
}

enum Lane {
    Ready(PartSender),
    Receiving,
    Received,
    Durable,
}

fn is_stopped(stopped: bool, window: Option<&UploadWindow>) -> bool {
    stopped || window.is_some_and(UploadWindow::is_cancelled)
}

async fn window_cancelled(signal: &mut Option<watch::Receiver<bool>>) {
    if let Some(signal) = signal {
        let _ = signal.wait_for(|cancelled| *cancelled).await;
    } else {
        std::future::pending::<()>().await;
    }
}

impl Lane {
    fn retry_allowed(&self, stopped: bool) -> bool {
        !stopped && matches!(self, Self::Ready(sender) if !sender.is_closed())
    }
}

struct Claim {
    sender: PartSender,
    lanes: Arc<Mutex<Vec<Lane>>>,
    index: usize,
    retryable: bool,
    stop: watch::Sender<bool>,
    complete: bool,
    window: Option<UploadWindow>,
}

impl Drop for Claim {
    fn drop(&mut self) {
        if let Ok(mut lanes) = self.lanes.lock() {
            if self.complete {
                lanes[self.index] = Lane::Received;
                return;
            }
            // No bytes from this lane entered the shared stream. The same
            // sender and its original credit can safely be handed back.
            if self.retryable
                && !is_stopped(*self.stop.borrow(), self.window.as_ref())
                && !self.sender.is_closed()
            {
                lanes[self.index] = Lane::Ready(self.sender.clone());
                return;
            }
        }
        if !self.complete {
            if let Some(window) = &self.window {
                window.cancel();
            }
            self.stop.send_replace(true);
        }
    }
}

fn invalid_input(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl Session {
    #[cfg(test)]
    fn new(parts: Vec<Part>, total: u64) -> io::Result<(Self, Body)> {
        Self::with_window(parts, total, None)
    }

    fn validate(parts: &[Part], total: u64) -> io::Result<()> {
        if parts.is_empty() || parts.len() > MAX_PARTS {
            return Err(invalid_input("并发区间数量无效"));
        }
        let mut next = 0;
        for part in parts {
            if part.start != next || part.end <= part.start || part.end > total {
                return Err(invalid_input("区间覆盖有缺口、重叠或越界"));
            }
            next = part.end;
        }
        if next != total {
            return Err(invalid_input("区间未覆盖声明长度"));
        }
        Ok(())
    }

    fn with_window(
        parts: Vec<Part>,
        total: u64,
        window: Option<UploadWindow>,
    ) -> io::Result<(Self, Body)> {
        Self::with_prefix_window(parts, total, 0, window)
    }

    fn with_prefix_window(
        parts: Vec<Part>,
        total: u64,
        durable_prefix: u64,
        window: Option<UploadWindow>,
    ) -> io::Result<(Self, Body)> {
        Self::validate(&parts, total)?;
        if durable_prefix >= total
            || (durable_prefix != 0 && !parts.iter().any(|part| part.end == durable_prefix))
        {
            return Err(invalid_input("原区间持久前缀不同"));
        }
        let (stop, stopped) = watch::channel(false);
        // An independent one-frame credit for every lane prevents a distant
        // range from consuming the earliest gap's receive credit. The next
        // frame cannot be polled while a lane already holds its credit.
        let mut senders = Vec::with_capacity(parts.len());
        let mut receivers = VecDeque::new();
        for part in &parts {
            if part.end <= durable_prefix {
                senders.push(Lane::Durable);
            } else {
                let (tx, rx) = mpsc::channel(1);
                senders.push(Lane::Ready(tx));
                receivers.push_back(rx);
            }
        }
        let window_signal = window.as_ref().map(UploadWindow::cancellation);
        let body = Body::from_stream(futures_util::stream::try_unfold(
            (
                receivers,
                stopped,
                stop.clone(),
                window.clone(),
                window_signal,
            ),
            |(mut receivers, mut stopped, stop, window, mut window_signal)| async move {
                while let Some(front) = receivers.front_mut() {
                    if is_stopped(*stopped.borrow(), window.as_ref()) {
                        return Err(invalid_input("区间上传已终止"));
                    }
                    let message = tokio::select! {
                        biased;
                        _ = stopped.changed() => return Err(invalid_input("区间上传已终止")),
                        _ = window_cancelled(&mut window_signal) => return Err(invalid_input("区间上传已终止")),
                        message = front.recv() => message,
                    };
                    if is_stopped(*stopped.borrow(), window.as_ref()) {
                        return Err(invalid_input("区间上传已终止"));
                    }
                    match message {
                        Some(Some(bytes)) => {
                            return Ok(Some((
                                bytes,
                                (receivers, stopped, stop, window, window_signal),
                            )));
                        }
                        Some(None) => {
                            receivers.pop_front();
                        }
                        None => return Err(invalid_input("区间上传未完成")),
                    }
                }
                Ok(None)
            },
        ));
        Ok((
            Self {
                parts,
                lanes: Arc::new(Mutex::new(senders)),
                stop,
                window,
                durable_prefix,
            },
            body,
        ))
    }

    fn cancel(&self) {
        if let Some(window) = &self.window {
            window.cancel();
        }
        self.stop.send_replace(true);
    }

    fn status(&self) -> io::Result<Value> {
        let lanes = self
            .lanes
            .lock()
            .map_err(|_| invalid_input("区间会话异常"))?;
        let stopped = is_stopped(*self.stop.borrow(), self.window.as_ref());
        let parts: Vec<_> = self.parts.iter().zip(lanes.iter()).map(|(part, lane)| {
            let status = match lane {
                Lane::Ready(_) => "awaiting",
                Lane::Receiving => "receiving",
                Lane::Received => "received",
                Lane::Durable => "durable",
            };
            json!({"start":part.start,"end":part.end,"status":status,"retry_allowed":lane.retry_allowed(stopped)})
        }).collect();
        Ok(
            json!({"status":if stopped {"cancelling"} else {"active"},"parts":parts,"durable_prefix":self.durable_prefix}),
        )
    }

    fn retry_allowed(&self, index: usize) -> bool {
        self.lanes.lock().is_ok_and(|lanes| {
            lanes.get(index).is_some_and(|lane| {
                lane.retry_allowed(is_stopped(*self.stop.borrow(), self.window.as_ref()))
            })
        })
    }

    fn claim(&self, index: usize) -> io::Result<Claim> {
        if is_stopped(*self.stop.borrow(), self.window.as_ref()) {
            return Err(invalid_input("区间上传已终止"));
        }
        let mut lanes = self
            .lanes
            .lock()
            .map_err(|_| invalid_input("区间会话异常"))?;
        let lane = lanes
            .get_mut(index)
            .ok_or_else(|| invalid_input("区间不存在"))?;
        if !lane.retry_allowed(is_stopped(*self.stop.borrow(), self.window.as_ref())) {
            return Err(invalid_input("区间已提交、正在接收或接收流水线已停止"));
        }
        let Lane::Ready(sender) = std::mem::replace(lane, Lane::Receiving) else {
            unreachable!()
        };
        Ok(Claim {
            sender,
            lanes: self.lanes.clone(),
            index,
            retryable: true,
            stop: self.stop.clone(),
            complete: false,
            window: self.window.clone(),
        })
    }
}

async fn receive(mut claim: Claim, mut body: Body, part: Part) -> io::Result<()> {
    let mut remaining = part.end - part.start;
    let mut hash = Sha256::new();
    let mut stopped = claim.stop.subscribe();
    let mut window_signal = claim.window.as_ref().map(UploadWindow::cancellation);
    loop {
        if is_stopped(*stopped.borrow(), claim.window.as_ref()) {
            return Err(invalid_input("区间上传已终止"));
        }
        let permit = tokio::select! {
            biased;
            _ = stopped.changed() => return Err(invalid_input("区间上传已终止")),
            _ = window_cancelled(&mut window_signal) => return Err(invalid_input("区间上传已终止")),
            permit = claim.sender.reserve() => permit.map_err(|_| invalid_input("区间消费者已停止"))?,
        };
        if is_stopped(*stopped.borrow(), claim.window.as_ref()) {
            return Err(invalid_input("区间上传已终止"));
        }
        let frame = tokio::select! {
            biased;
            _ = stopped.changed() => return Err(invalid_input("区间上传已终止")),
            _ = window_cancelled(&mut window_signal) => return Err(invalid_input("区间上传已终止")),
            frame = body.frame() => frame,
        };
        if is_stopped(*stopped.borrow(), claim.window.as_ref()) {
            return Err(invalid_input("区间上传已终止"));
        }
        let Some(frame) = frame else {
            claim.retryable = false;
            if remaining != 0 || <[u8; 32]>::from(hash.finalize()) != part.digest {
                return Err(invalid_input("区间长度或摘要不符"));
            }
            permit.send(None);
            claim.complete = true;
            return Ok(());
        };
        let frame =
            frame.map_err(|_| io::Error::new(io::ErrorKind::ConnectionReset, "区间正文中断"))?;
        let retryable = claim.retryable;
        claim.retryable = false;
        let data = frame
            .into_data()
            .map_err(|_| invalid_input("区间正文包含无效帧"))?;
        if data.len() > MAX_FRAME {
            return Err(invalid_input("区间接收帧超过上限"));
        }
        remaining = remaining
            .checked_sub(data.len() as u64)
            .ok_or_else(|| invalid_input("区间正文超过声明长度"))?;
        hash.update(&data);
        if !data.is_empty() {
            permit.send(Some(data));
        } else {
            claim.retryable = retryable;
        }
    }
}

use crate::managed_catalog::{ActiveFileRequest, ActiveUploadProgress, PublishOutcome};
use uuid::Uuid;

const MODE: &str = "x-tapers-range-mode";
const PLAN: &str = "x-tapers-range-plan";
const SESSION: &str = "x-tapers-range-session";
const PROTOCOL: &str = "concurrent-v1";
const MAX_SESSIONS: usize = 4;

#[derive(Clone, Default)]
pub(super) struct Registry(Arc<Mutex<HashMap<Uuid, Arc<Upload>>>>);

/// Releases a local slot if the request disappears during FDB registration.
struct PendingSession {
    registry: Registry,
    id: Uuid,
    registered: bool,
}

impl Drop for PendingSession {
    fn drop(&mut self) {
        if !self.registered
            && let Ok(mut entries) = self.registry.0.lock()
            && let Some(upload) = entries.remove(&self.id)
        {
            upload.transfer.cancel();
        }
    }
}

struct Upload {
    intent: ActiveFileRequest,
    route: ActiveLibraryRoute,
    transfer: Session,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WirePart {
    start: u64,
    end: u64,
    sha256: String,
}

fn header_value<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> Option<&'a str> {
    if headers.get_all(name).iter().count() != 1 {
        return None;
    }
    headers.get(name)?.to_str().ok()
}

fn parse_plan(headers: &axum::http::HeaderMap) -> Option<Vec<Part>> {
    let raw = header_value(headers, PLAN)?;
    if raw.len() > 2048 {
        return None;
    }
    let parts: Vec<WirePart> = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(raw).ok()?).ok()?;
    parts
        .into_iter()
        .map(|part| {
            if part.sha256.len() != 64 || !part.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return None;
            }
            let mut digest = [0; 32];
            for (index, out) in digest.iter_mut().enumerate() {
                *out = u8::from_str_radix(&part.sha256[index * 2..index * 2 + 2], 16).ok()?;
            }
            Some(Part {
                start: part.start,
                end: part.end,
                digest,
            })
        })
        .collect()
}

fn valid_headers(headers: &axum::http::HeaderMap) -> bool {
    header_value(headers, MODE) == Some(PROTOCOL)
        && ![
            "transfer-encoding",
            "range",
            "if-match",
            "if-none-match",
            "if-range",
            "if-modified-since",
            "if-unmodified-since",
            "x-tapers-forwarded",
            "x-tapers-native-drive-write",
        ]
        .iter()
        .any(|name| headers.contains_key(*name))
}

async fn identity(
    ctx: &Context,
    serial: &str,
    request: &mut Request,
) -> Result<(ActiveLibraryRoute, ActiveFileRequest), Response> {
    if !valid_headers(request.headers()) {
        return Err(invalid("需要协商 concurrent-v1 区间协议"));
    }
    let route = upload::local_upload_route(ctx, serial).await?;
    let intent = upload::parse(request, serial, route).map_err(invalid)?;
    let pool = intent
        .pool_id
        .ok_or_else(|| invalid("上传需要池"))?
        .to_string();
    require_file_pool_scope(ctx, serial, route, &pool, request.headers())
        .await
        .map_err(|e| *e)?;
    Ok((route, intent))
}

pub(super) async fn capabilities(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    mut request: Request,
) -> Response {
    if request.headers().contains_key(SESSION) {
        return match existing(&ctx, &serial, &mut request).await {
            Ok(upload) => match upload.transfer.status() {
                Ok(status) => reply(StatusCode::ACCEPTED, status),
                Err(error) => unavailable(&error.to_string()),
            },
            Err(response) => response,
        };
    }
    reply(
        StatusCode::OK,
        json!({"mode":PROTOCOL,"max_parts":MAX_PARTS,"new_root_file_only":true,"node_affinity":true,"session_seconds":SESSION_TIMEOUT.as_secs()}),
    )
}

fn range_plan_error(error: CatalogError) -> Response {
    if matches!(error.domain(), CatalogError::IdempotencyMismatch) {
        reply(StatusCode::CONFLICT, json!({"error":"range_plan_mismatch"}))
    } else {
        catalog_error(error)
    }
}

pub(super) async fn create(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    mut request: Request,
) -> Response {
    let (route, intent) = match identity(&ctx, &serial, &mut request).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let Some(budget) = ctx.upload_budget else {
        return unavailable("未启用 FDB writer");
    };
    if intent.expected_version.is_some()
        || intent.parent_path != b"/"
        || !drive_upload::supports_direct(&intent)
        || intent.expected_size > budget.download_bytes
    {
        return invalid("区间会话需要支持直写的新根目录文件");
    }
    if header_value(request.headers(), "content-length") != Some("0")
        || request.headers().contains_key(header::CONTENT_RANGE)
        || request.headers().contains_key(SESSION)
    {
        return invalid("区间协商请求必须无正文");
    }
    let Some(parts) = parse_plan(request.headers()) else {
        return invalid("区间计划无效");
    };
    if let Err(error) = Session::validate(&parts, intent.expected_size) {
        return invalid(&error.to_string());
    }
    if let Err(error) = ctx.catalog.check_range_plan(route, &intent, &parts).await {
        return range_plan_error(error);
    }
    let resume = match ctx.catalog.active_upload_progress(&intent, route).await {
        Ok(ActiveUploadProgress::Ready) => None,
        Ok(ActiveUploadProgress::Pending) => {
            match ctx.catalog.range_resume_target(route, &intent).await {
                Ok(Some(target)) => Some(target),
                Ok(None) => {
                    return reply(StatusCode::CONFLICT, json!({"error":"upload_not_ready"}));
                }
                Err(error) => return catalog_error(error),
            }
        }
        Ok(ActiveUploadProgress::Terminal(PublishOutcome::AlreadyApplied(version))) => {
            return reply(
                StatusCode::OK,
                json!({"status":"committed","version":version}),
            );
        }
        Ok(_) => return reply(StatusCode::CONFLICT, json!({"error":"upload_not_ready"})),
        Err(e) => return catalog_error(e),
    };
    let drives = ctx.drives_for_library(&serial);
    if drives.is_empty() {
        return upload::not_dispatched();
    }
    let Some(runtime) = &ctx.owner else {
        return unavailable("未启用 FDB writer");
    };
    let Ok(permit) = runtime.requests.clone().try_acquire_owned() else {
        return unavailable("http_busy");
    };
    let window = match UploadWindow::acquire(parts.len()) {
        Ok(window) => window,
        Err(error) => return unavailable(&error.to_string()),
    };
    let durable_prefix = resume.as_ref().map_or(0, |target| target.length);
    let (session, body) = match Session::with_prefix_window(
        parts,
        intent.expected_size,
        durable_prefix,
        Some(window.clone()),
    ) {
        Ok(value) => value,
        Err(error) => return invalid(&error.to_string()),
    };
    let id = Uuid::new_v4();
    let upload = Arc::new(Upload {
        intent: intent.clone(),
        route,
        transfer: session,
    });
    {
        let Ok(mut entries) = ctx.range_uploads.0.lock() else {
            return unavailable("区间会话异常");
        };
        if entries.len() >= MAX_SESSIONS {
            return unavailable("并发区间会话已满");
        }
        if entries.values().any(|current| {
            current.intent.namespace == intent.namespace
                && current.intent.operation_id == intent.operation_id
        }) {
            return reply(
                StatusCode::CONFLICT,
                json!({"error":"range_session_exists"}),
            );
        }
        entries.insert(id, upload.clone());
    }
    // Only an admitted session may allocate a persistent plan. Keep the
    // bounded registry entry while the FDB commit is pending.
    let mut pending_session = PendingSession {
        registry: ctx.range_uploads.clone(),
        id,
        registered: false,
    };
    if let Err(error) = ctx
        .catalog
        .remember_range_plan(route, &intent, &upload.transfer.parts)
        .await
    {
        return range_plan_error(error);
    }
    pending_session.registered = true;
    // Keep a single original whole-object executor; no range is an independent
    // physical member. The synthetic body preserves the direct transfer path.
    let (mut request_parts, _) = request.into_parts();
    request_parts.headers.remove(PLAN);
    request_parts.headers.remove(MODE);
    request_parts.headers.insert(
        header::CONTENT_LENGTH,
        (intent.expected_size - durable_prefix)
            .to_string()
            .parse()
            .expect("数字长度"),
    );
    let request = Request::from_parts(request_parts, body);
    let (admitted, ready) = tokio::sync::oneshot::channel();
    let work = tokio::spawn(async move {
        let work = drive_upload::write_range(
            &ctx, route, intent, request, &drives, budget, permit, window, resume, admitted,
        );
        tokio::pin!(work);
        let response = tokio::select! {
            response = &mut work => response,
            _ = tokio::time::sleep(SESSION_TIMEOUT) => {
                upload.transfer.cancel();
                work.await
            }
        };
        upload.transfer.cancel();
        if let Ok(mut entries) = ctx.range_uploads.0.lock() {
            entries.remove(&id);
        }
        log::info!(
            "区间会话 {id} 已结束，HTTP {}，最终回执按原操作查询",
            response.status()
        );
        response
    });
    match tokio::time::timeout(Duration::from_secs(15), ready).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => return work.await.unwrap_or_else(|_| unavailable("区间会话异常")),
        Err(_) => return unavailable("区间会话正在等待写驱准入，请按原请求重试"),
    }
    reply(
        StatusCode::ACCEPTED,
        json!({"mode":PROTOCOL,"session":id,"status":"receiving","durable_prefix":durable_prefix}),
    )
}

async fn existing(
    ctx: &Context,
    serial: &str,
    request: &mut Request,
) -> Result<Arc<Upload>, Response> {
    let (route, intent) = identity(ctx, serial, request).await?;
    let id = header_value(request.headers(), SESSION)
        .and_then(|raw| Uuid::parse_str(raw).ok())
        .ok_or_else(|| invalid("区间会话身份无效"))?;
    let upload = ctx
        .range_uploads
        .0
        .lock()
        .map_err(|_| unavailable("区间会话异常"))?
        .get(&id)
        .cloned()
        .ok_or_else(|| {
            reply(
                StatusCode::NOT_FOUND,
                json!({"error":"range_session_not_found"}),
            )
        })?;
    if upload.intent != intent || upload.route != route {
        return Err(reply(
            StatusCode::CONFLICT,
            json!({"error":"range_session_identity_changed"}),
        ));
    }
    Ok(upload)
}

pub(super) async fn put(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    mut request: Request,
) -> Response {
    let upload = match existing(&ctx, &serial, &mut request).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let headers = request.headers();
    if headers.contains_key(PLAN) {
        return invalid("区间计划已固定");
    }
    let range = header_value(headers, "content-range");
    let length = header_value(headers, "content-length").and_then(|raw| raw.parse::<u64>().ok());
    let Some((index, part)) = upload.transfer.parts.iter().enumerate().find(|(_, part)| {
        range
            == Some(&format!(
                "bytes {}-{}/{}",
                part.start,
                part.end - 1,
                upload.intent.expected_size
            ))
            && length == Some(part.end - part.start)
    }) else {
        return invalid("区间或声明长度与固定计划不一致");
    };
    let claim = match upload.transfer.claim(index) {
        Ok(claim) => claim,
        Err(e) => return reply(StatusCode::CONFLICT, json!({"error":e.to_string()})),
    };
    match receive(claim, request.into_body(), part.clone()).await {
        Ok(()) => reply(
            StatusCode::ACCEPTED,
            json!({"status":"received","start":part.start,"end":part.end}),
        ),
        Err(e)
            if e.kind() == io::ErrorKind::ConnectionReset
                && !is_stopped(
                    *upload.transfer.stop.borrow(),
                    upload.transfer.window.as_ref(),
                ) =>
        {
            reply(
                StatusCode::CONFLICT,
                json!({"error":"range_body_interrupted","retry_allowed":upload.transfer.retry_allowed(index),"start":part.start,"end":part.end}),
            )
        }
        Err(e) => invalid(&e.to_string()),
    }
}

pub(super) async fn cancel(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    mut request: Request,
) -> Response {
    let upload = match existing(&ctx, &serial, &mut request).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    upload.transfer.cancel();
    reply(StatusCode::ACCEPTED, json!({"status":"cancelling"}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn eight_ranges_stream_in_offset_order_before_file_complete() {
        let plan: Vec<_> = (0..8)
            .map(|index| Part {
                start: index * 3,
                end: index * 3 + 3,
                digest: Sha256::digest([index as u8; 3]).into(),
            })
            .collect();
        let (session, body) = Session::new(plan, 24).unwrap();
        let tasks: Vec<_> = (1..8)
            .rev()
            .map(|i| {
                let sender = session.claim(i).unwrap();
                tokio::spawn(receive(
                    sender,
                    Body::from(vec![i as u8; 3]),
                    session.parts[i].clone(),
                ))
            })
            .collect();
        let mut stream = body.into_data_stream();
        use futures_util::StreamExt;
        let sender = session.claim(0).unwrap();
        let first = tokio::spawn(receive(
            sender,
            Body::from(vec![0; 3]),
            session.parts[0].clone(),
        ));
        assert_eq!(stream.next().await.unwrap().unwrap(), &[0; 3][..]);
        assert!(session.claim(0).is_err());
        let mut all = vec![0; 3];
        while let Some(piece) = stream.next().await {
            all.extend_from_slice(&piece.unwrap());
        }
        first.await.unwrap().unwrap();
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        assert_eq!(all, (0..8).flat_map(|i| [i; 3]).collect::<Vec<_>>());
    }

    fn part(start: u64, end: u64, byte: u8) -> Part {
        Part {
            start,
            end,
            digest: Sha256::digest(vec![byte; (end - start) as usize]).into(),
        }
    }

    #[test]
    fn plan_rejects_holes_overlaps_duplicates_and_out_of_bounds() {
        for parts in [
            vec![part(1, 3, 0)],
            vec![part(0, 2, 0), part(3, 4, 0)],
            vec![part(0, 2, 0), part(1, 4, 0)],
            vec![part(0, 2, 0), part(0, 2, 0)],
            vec![part(0, 5, 0)],
            vec![part(0, 3, 0)],
        ] {
            assert!(Session::new(parts, 4).is_err());
        }
    }

    #[test]
    fn cancelled_range_keeps_window_until_claim_and_body_are_released() {
        let pool = Arc::new(tokio::sync::Semaphore::new(64));
        let window = UploadWindow::acquire_from(&pool, 2).unwrap();
        let available = pool.available_permits();
        let (session, body) =
            Session::with_window(vec![part(0, 2, 0), part(2, 4, 1)], 4, Some(window.clone()))
                .unwrap();
        let claim = session.claim(1).unwrap();
        drop(window);
        session.cancel();
        drop(session);
        drop(body);
        assert_eq!(pool.available_permits(), available);
        drop(claim);
        assert_eq!(pool.available_permits(), 64);
    }

    #[tokio::test]
    async fn cancel_releases_queued_later_pages_and_last_window_credit() {
        use futures_util::{StreamExt, poll};
        let pool = Arc::new(tokio::sync::Semaphore::new(64));
        let window = UploadWindow::acquire_from(&pool, 8).unwrap();
        let remaining = pool.available_permits();
        assert_eq!(remaining, 64 - 20 - 8);
        let frame = MAX_FRAME as u64;
        let plan = (0..8)
            .map(|i| part(i * frame, (i + 1) * frame, i as u8))
            .collect();
        let (session, body) = Session::with_window(plan, 8 * frame, Some(window)).unwrap();

        // Keep the first lane empty. Every later lane queues its original
        // page, then waits for credit to report EOF.
        let mut producers = Vec::new();
        let mut pages = Vec::new();
        for i in 1..8 {
            let page: Arc<[u8]> = Arc::from(vec![i as u8; MAX_FRAME]);
            pages.push(Arc::downgrade(&page));
            let mut producer = Box::pin(receive(
                session.claim(i).unwrap(),
                Body::from(Bytes::from_owner(page)),
                session.parts[i].clone(),
            ));
            assert!(poll!(producer.as_mut()).is_pending());
            producers.push(producer);
            assert_eq!(pool.available_permits(), remaining);
        }

        session.cancel();
        drop(session);
        for mut producer in producers {
            assert!(matches!(
                poll!(producer.as_mut()),
                std::task::Poll::Ready(Err(_))
            ));
        }
        assert!(pages.iter().all(|page| page.upgrade().is_some()));
        assert_eq!(pool.available_permits(), remaining);
        let mut stream = body.into_data_stream();
        assert!(matches!(
            poll!(stream.next()),
            std::task::Poll::Ready(Some(Err(_)))
        ));
        assert!(pages.iter().all(|page| page.upgrade().is_none()));
        assert_eq!(pool.available_permits(), 64);
    }

    #[tokio::test]
    async fn far_lane_is_backpressured_while_first_lacks_data() {
        use futures_util::StreamExt;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (session, body) = Session::new(vec![part(0, 2, 0), part(2, 4, 1)], 4).unwrap();
        let polls = Arc::new(AtomicUsize::new(0));
        let progress = polls.clone();
        let far = Body::from_stream(futures_util::stream::iter((0..2).map(move |_| {
            progress.fetch_add(1, Ordering::SeqCst);
            Ok::<_, io::Error>(Bytes::from_static(&[1]))
        })));
        let sender = session.claim(1).unwrap();
        let later = tokio::spawn(receive(sender, far, session.parts[1].clone()));
        let mut stream = body.into_data_stream();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), stream.next())
                .await
                .is_err()
        );
        assert_eq!(
            polls.load(Ordering::SeqCst),
            1,
            "only one receive credit exists for a later range"
        );
        let sender = session.claim(0).unwrap();
        let first = tokio::spawn(receive(
            sender,
            Body::from(vec![0; 2]),
            session.parts[0].clone(),
        ));
        let mut result = Vec::new();
        while let Some(frame) = stream.next().await {
            result.extend(frame.unwrap());
        }
        assert_eq!(result, [0, 0, 1, 1]);
        first.await.unwrap().unwrap();
        later.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn range_order_retains_original_receive_page_references() {
        use futures_util::StreamExt;
        let first = Bytes::from(vec![0; 137]);
        let later = Bytes::from(vec![1; 219]);
        let (session, body) = Session::new(vec![part(0, 137, 0), part(137, 356, 1)], 356).unwrap();
        let right = tokio::spawn(receive(
            session.claim(1).unwrap(),
            Body::from(later.clone()),
            session.parts[1].clone(),
        ));
        let left = tokio::spawn(receive(
            session.claim(0).unwrap(),
            Body::from(first.clone()),
            session.parts[0].clone(),
        ));
        let mut stream = body.into_data_stream();
        assert_eq!(
            stream.next().await.unwrap().unwrap().as_ptr(),
            first.as_ptr()
        );
        assert_eq!(
            stream.next().await.unwrap().unwrap().as_ptr(),
            later.as_ptr()
        );
        assert!(stream.next().await.is_none());
        left.await.unwrap().unwrap();
        right.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn window_cancellation_wakes_pending_receive_and_synthetic_body() {
        use futures_util::{StreamExt, poll};
        let pool = Arc::new(tokio::sync::Semaphore::new(64));
        let window = UploadWindow::acquire_from(&pool, 1).unwrap();
        let (session, _body) =
            Session::with_window(vec![part(0, 2, 0)], 2, Some(window.clone())).unwrap();
        let network = Body::from_stream(futures_util::stream::pending::<io::Result<Bytes>>());
        let mut receiving = Box::pin(receive(
            session.claim(0).unwrap(),
            network,
            session.parts[0].clone(),
        ));
        assert!(poll!(receiving.as_mut()).is_pending());
        window.cancel();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), receiving)
                .await
                .unwrap()
                .is_err()
        );

        let window = UploadWindow::acquire_from(&pool, 1).unwrap();
        let (_session, body) =
            Session::with_window(vec![part(0, 2, 0)], 2, Some(window.clone())).unwrap();
        let mut stream = body.into_data_stream();
        let mut next = Box::pin(stream.next());
        assert!(poll!(next.as_mut()).is_pending());
        window.cancel();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), next)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }

    #[tokio::test]
    async fn cancelled_window_with_open_consumer_never_reopens_lane() {
        let pool = Arc::new(tokio::sync::Semaphore::new(64));
        let window = UploadWindow::acquire_from(&pool, 2).unwrap();
        let (session, _body) =
            Session::with_window(vec![part(0, 2, 0), part(2, 4, 1)], 4, Some(window.clone()))
                .unwrap();
        let claim = session.claim(0).unwrap();
        window.cancel();
        assert_eq!(
            session.status().unwrap()["parts"][1]["retry_allowed"],
            false
        );
        assert!(session.claim(1).is_err());
        assert!(
            receive(claim, Body::from(vec![0; 2]), session.parts[0].clone())
                .await
                .is_err()
        );
        assert!(session.claim(0).is_err());
        assert!(*session.stop.borrow());
    }

    #[tokio::test]
    async fn closed_consumer_never_advertises_or_accepts_retry() {
        let (session, body) = Session::new(vec![part(0, 2, 0)], 2).unwrap();
        drop(body);
        assert_eq!(
            session.status().unwrap()["parts"][0]["retry_allowed"],
            false
        );
        assert!(session.claim(0).is_err());
    }

    #[tokio::test]
    async fn disconnect_without_handoff_can_retry_original_lane() {
        use futures_util::StreamExt;
        let (session, body) = Session::new(vec![part(0, 2, 0), part(2, 4, 1)], 4).unwrap();
        let mut stream = body.into_data_stream();
        let first = tokio::spawn(receive(
            session.claim(0).unwrap(),
            Body::from(vec![0; 2]),
            session.parts[0].clone(),
        ));
        assert_eq!(stream.next().await.unwrap().unwrap(), &[0, 0][..]);
        first.await.unwrap().unwrap();
        let broken = Body::from_stream(futures_util::stream::iter([Err::<Bytes, _>(
            io::Error::from(io::ErrorKind::ConnectionReset),
        )]));
        receive(session.claim(1).unwrap(), broken, session.parts[1].clone())
            .await
            .unwrap_err();
        let second = tokio::spawn(receive(
            session.claim(1).unwrap(),
            Body::from(vec![1; 2]),
            session.parts[1].clone(),
        ));
        assert_eq!(stream.next().await.unwrap().unwrap(), &[1, 1][..]);
        assert!(stream.next().await.is_none());
        second.await.unwrap().unwrap();
        assert!(session.claim(1).is_err());
    }

    #[tokio::test]
    #[ignore = "isolated FDB; bounded Range plan admission and request retention"]
    async fn rejected_range_sessions_do_not_allocate_persistent_plans() {
        use crate::daemon::{
            drive::DriveHandle, file_service::FileService, runtime::RuntimeContext,
        };
        use crate::managed_catalog::{PoolPolicy, PoolRecord, WindowOutcome};
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
        let ns = Uuid::new_v4();
        let serial = format!("RANGE-SLOTS-{ns}");
        let route = catalog
            .init_test_whole_library_route(&serial, ns)
            .await
            .unwrap();
        catalog
            .claim_active_owner_epoch(&serial, 100)
            .await
            .unwrap();
        let pool = PoolRecord {
            id: Uuid::new_v4(),
            library_serial: serial.clone(),
            name: "range".into(),
            file_limit: 10,
            created_at_millis: 1_793_405_000_123,
            policy: PoolPolicy::default(),
            revision: 1,
        };
        catalog
            .create_active_pool(&serial, route, 100, &pool)
            .await
            .unwrap();
        let window = catalog.request_window(ns).await.unwrap();
        let root = std::env::temp_dir().join(format!("range-slots-{ns}"));
        let (exec, _device) = std::sync::mpsc::channel();
        let (node, _events) = std::sync::mpsc::channel();
        let drive = DriveHandle {
            library: serial.clone(),
            drive: "range-no-device".into(),
            context: Arc::new(RuntimeContext {
                files: FileService::new(root.clone()).unwrap(),
                status: Arc::new(Mutex::new(Default::default())),
                exec: Mutex::new(exec),
                node: Mutex::new(node),
                client_addrs: Default::default(),
                wait_timeout: Duration::from_secs(10),
            }),
            read_control: None,
        };
        let registry = http::DynamicLibraryRegistry::from_static(
            BTreeMap::from([(serial.clone(), route)]),
            BTreeMap::new(),
            vec![drive],
            Default::default(),
            Vec::new(),
            String::new(),
        );
        let ctx = owner_context_with_registry(
            catalog.clone(),
            registry,
            HashMap::new(),
            Some(Default::default()),
        );
        let bytes = vec![0; MAX_FRAME];
        let digest = Sha256::digest(&bytes);
        let plan = vec![part(0, MAX_FRAME as u64, 0)];
        let request = |operation: Uuid| {
            let wire = json!({
                "version":2,"namespace":ns,"operation":operation,"epoch":window.accepting,
                "parent":Uuid::new_v4(),"file":Uuid::new_v4(),"previous":null,"barcode":null,
                "size":MAX_FRAME,"sha256":http::upload::hex(&digest)
            });
            axum::http::Request::builder()
                .method("POST")
                .uri(format!(
                    "/v1/fdb/range-uploads/{serial}?pool={}&path={}",
                    pool.id,
                    URL_SAFE_NO_PAD.encode(b"/original")
                ))
                .header(MODE, PROTOCOL)
                .header("content-length", 0)
                .header(
                    "x-tapers-fdb-write",
                    URL_SAFE_NO_PAD.encode(wire.to_string()),
                )
                .header(
                    PLAN,
                    URL_SAFE_NO_PAD.encode(
                        json!([{"start":0,"end":MAX_FRAME,"sha256":http::upload::hex(&digest)}])
                            .to_string(),
                    ),
                )
                .body(Body::empty())
                .unwrap()
        };
        for _ in 0..MAX_SESSIONS {
            let original = upload::parse(&request(Uuid::new_v4()), &serial, route).unwrap();
            let (transfer, _body) = Session::new(plan.clone(), MAX_FRAME as u64).unwrap();
            ctx.range_uploads.0.lock().unwrap().insert(
                Uuid::new_v4(),
                Arc::new(Upload {
                    intent: original,
                    route,
                    transfer,
                }),
            );
        }
        for _ in 0..(2 * MAX_SESSIONS) {
            let rejected = create(
                State(ctx.clone()),
                Path(serial.clone()),
                request(Uuid::new_v4()),
            )
            .await;
            assert_eq!(rejected.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
        assert_eq!(catalog.fixture_range_plan_count(ns).await.unwrap(), 0);
        ctx.range_uploads.0.lock().unwrap().clear();
        let original = upload::parse(&request(Uuid::new_v4()), &serial, route).unwrap();
        catalog
            .remember_range_plan(route, &original, &plan)
            .await
            .unwrap();
        assert_eq!(catalog.fixture_range_plan_count(ns).await.unwrap(), 1);
        assert!(matches!(
            catalog
                .rotate_active_request_epoch(ns, &serial, 100, window.accepting)
                .await
                .unwrap(),
            WindowOutcome::Advanced(_)
        ));
        assert!(matches!(
            catalog
                .advance_active_request_floor(
                    ns,
                    &serial,
                    100,
                    window.first_retained,
                    window.accepting + 1
                )
                .await
                .unwrap(),
            WindowOutcome::Advanced(_)
        ));
        assert_eq!(
            catalog
                .purge_active_expired_requests(ns, &serial, 100, 1)
                .await
                .unwrap(),
            1
        );
        assert_eq!(catalog.fixture_range_plan_count(ns).await.unwrap(), 0);
        drop(ctx);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；原生区间接口身份和接收流水线，不访问设备"]
    async fn native_range_retry_preserves_identity_and_plan() {
        use crate::managed_catalog::{PoolPolicy, PoolRecord};
        use futures_util::StreamExt;
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
        let namespace = Uuid::new_v4();
        let serial = format!("RANGE-{namespace}");
        let route = catalog
            .init_test_whole_library_route(&serial, namespace)
            .await
            .unwrap();
        catalog
            .claim_active_owner_epoch(&serial, 100)
            .await
            .unwrap();
        let pool = PoolRecord {
            id: Uuid::new_v4(),
            library_serial: serial.clone(),
            name: "range".into(),
            file_limit: 200_000,
            created_at_millis: 1_793_405_000_123,
            policy: PoolPolicy::default(),
            revision: 1,
        };
        catalog
            .create_active_pool(&serial, route, 100, &pool)
            .await
            .unwrap();
        let ctx = owner_context(
            catalog,
            BTreeMap::from([(serial.clone(), route)]),
            HashMap::new(),
            Some(Default::default()),
        );
        let session_id = Uuid::new_v4();
        let first_bytes = vec![0; MAX_FRAME];
        let second_bytes = vec![1; MAX_FRAME];
        let mut digest = Sha256::new();
        digest.update(&first_bytes);
        digest.update(&second_bytes);
        let total = 2 * MAX_FRAME;
        let first_range = format!("bytes 0-{}/{total}", MAX_FRAME - 1);
        let second_range = format!("bytes {}-{}/{total}", MAX_FRAME, total - 1);
        let overlap = format!("bytes 1-{MAX_FRAME}/{total}");
        let raw = json!({"version":2,"namespace":namespace,"operation":Uuid::new_v4(),"epoch":100,"parent":Uuid::new_v4(),"file":Uuid::new_v4(),"previous":null,"barcode":null,"size":total,"sha256":http::upload::hex(&digest.finalize())});
        let uri = format!(
            "/v1/fdb/range-uploads/{serial}?pool={}&path={}",
            pool.id,
            URL_SAFE_NO_PAD.encode(b"/original")
        );
        let request = |identity: &Value, body: Body, range: Option<&str>| {
            let mut request = axum::http::Request::builder()
                .method(if range.is_some() { "PUT" } else { "GET" })
                .uri(&uri)
                .header(MODE, PROTOCOL)
                .header(SESSION, session_id.to_string())
                .header(
                    "x-tapers-fdb-write",
                    URL_SAFE_NO_PAD.encode(identity.to_string()),
                );
            if let Some(range) = range {
                request = request
                    .header("content-range", range)
                    .header("content-length", MAX_FRAME.to_string());
            }
            request.body(body).unwrap()
        };
        let (transfer, body) = Session::new(
            vec![
                part(0, MAX_FRAME as u64, 0),
                part(MAX_FRAME as u64, total as u64, 1),
            ],
            total as u64,
        )
        .unwrap();
        let intent = upload::parse(&request(&raw, Body::empty(), None), &serial, route).unwrap();
        assert!(drive_upload::supports_direct(&intent));
        // Exercise the actual scoped HTTP handlers against an original, already
        // negotiated receive pipeline independently of device availability.
        ctx.range_uploads.0.lock().unwrap().insert(
            session_id,
            Arc::new(Upload {
                intent,
                route,
                transfer,
            }),
        );
        let path = || Path(serial.clone());
        let state = State(ctx.clone());
        let (closed, closed_body) =
            Session::new(vec![part(0, total as u64, 0)], total as u64).unwrap();
        drop(closed_body);
        let original = ctx
            .range_uploads
            .0
            .lock()
            .unwrap()
            .get(&session_id)
            .unwrap()
            .clone();
        ctx.range_uploads.0.lock().unwrap().insert(
            session_id,
            Arc::new(Upload {
                intent: original.intent.clone(),
                route,
                transfer: closed,
            }),
        );
        let response =
            capabilities(state.clone(), path(), request(&raw, Body::empty(), None)).await;
        let status: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(status["parts"][0]["retry_allowed"], false);
        let mut closed_put = request(
            &raw,
            Body::empty(),
            Some(&format!("bytes 0-{}/{total}", total - 1)),
        );
        closed_put
            .headers_mut()
            .insert(header::CONTENT_LENGTH, total.to_string().parse().unwrap());
        let response = put(state.clone(), path(), closed_put).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let result: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_ne!(result["retry_allowed"], true);
        ctx.range_uploads
            .0
            .lock()
            .unwrap()
            .insert(session_id, original);

        let mut stream = body.into_data_stream();
        let first = tokio::spawn(put(
            state.clone(),
            path(),
            request(&raw, Body::from(first_bytes.clone()), Some(&first_range)),
        ));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            first_bytes.as_slice()
        );
        assert_eq!(first.await.unwrap().status(), StatusCode::ACCEPTED);
        let broken = Body::from_stream(futures_util::stream::iter([Err::<Bytes, _>(
            io::Error::from(io::ErrorKind::ConnectionReset),
        )]));
        let response = put(
            state.clone(),
            path(),
            request(&raw, broken, Some(&second_range)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let value: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(value["retry_allowed"], true);
        let response =
            capabilities(state.clone(), path(), request(&raw, Body::empty(), None)).await;
        let status: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(status["parts"][0]["status"], "received");
        assert_eq!(status["parts"][0]["retry_allowed"], false);
        assert_eq!(status["parts"][1]["retry_allowed"], true);
        let mut wrong = raw.clone();
        wrong["file"] = json!(Uuid::new_v4());
        assert_eq!(
            put(
                state.clone(),
                path(),
                request(
                    &wrong,
                    Body::from(second_bytes.clone()),
                    Some(&second_range)
                )
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            put(
                state.clone(),
                path(),
                request(&raw, Body::from(second_bytes.clone()), Some(&overlap))
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
        let second = tokio::spawn(put(
            state.clone(),
            path(),
            request(&raw, Body::from(second_bytes.clone()), Some(&second_range)),
        ));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            second_bytes.as_slice()
        );
        assert!(stream.next().await.is_none());
        assert_eq!(second.await.unwrap().status(), StatusCode::ACCEPTED);
        assert_eq!(
            put(
                state,
                path(),
                request(&raw, Body::from(second_bytes.clone()), Some(&second_range))
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );
    }

    #[tokio::test]
    async fn disconnect_after_prefix_cancels_a_waiting_lane() {
        use futures_util::StreamExt;
        let (session, body) = Session::new(vec![part(0, 2, 0), part(2, 4, 1)], 4).unwrap();
        let right = tokio::spawn(receive(
            session.claim(1).unwrap(),
            Body::from(vec![1; 2]),
            session.parts[1].clone(),
        ));
        let broken = Body::from_stream(futures_util::stream::iter([
            Ok(Bytes::from_static(&[0])),
            Err(io::Error::from(io::ErrorKind::ConnectionReset)),
        ]));
        let left = tokio::spawn(receive(
            session.claim(0).unwrap(),
            broken,
            session.parts[0].clone(),
        ));
        let mut stream = body.into_data_stream();
        loop {
            match stream.next().await {
                Some(Ok(piece)) => assert_eq!(piece, &[0][..]),
                Some(Err(_)) => break,
                None => panic!("disconnected range appeared complete"),
            }
        }
        left.await.unwrap().unwrap_err();
        right.await.unwrap().unwrap_err();
    }

    #[tokio::test]
    async fn wrong_length_digest_and_cancel_never_complete() {
        use futures_util::StreamExt;
        for (data, cancel) in [
            (vec![0], false),
            (vec![0; 3], false),
            (vec![7; 2], false),
            (vec![0; 2], true),
        ] {
            let (session, body) = Session::new(vec![part(0, 2, 0), part(2, 4, 1)], 4).unwrap();
            let sender = session.claim(1).unwrap();
            let later = tokio::spawn(receive(
                sender,
                Body::from(vec![1; 2]),
                session.parts[1].clone(),
            ));
            let sender = session.claim(0).unwrap();
            let mut stream = body.into_data_stream();
            if cancel {
                session.cancel();
                drop(sender);
            } else {
                let first =
                    tokio::spawn(receive(sender, Body::from(data), session.parts[0].clone()));
                // Drain to the terminal read error, since receive can emit a
                // prefix before verifying the lane's final length and digest.
                loop {
                    match stream.next().await {
                        Some(Err(_)) => break,
                        Some(Ok(_)) => {}
                        None => panic!("failed range appeared complete"),
                    }
                }
                first.await.unwrap().unwrap_err();
            }
            if cancel {
                assert!(stream.next().await.unwrap().is_err());
            }
            drop(stream);
            assert!(later.await.unwrap().is_err());
        }
    }
}

#[cfg(test)]
pub(crate) fn fixture_range_body(data: Bytes) -> Body {
    fixture_range_body_with_abort(data, None, None, MAX_PARTS)
}

#[cfg(test)]
pub(in crate::daemon) fn fixture_range_body_with_window(
    data: Bytes,
    window: UploadWindow,
    parts: usize,
) -> Body {
    fixture_range_body_with_abort(data, None, Some(window), parts)
}

#[cfg(test)]
fn fixture_range_body_with_abort(
    data: Bytes,
    abort_after_write: Option<Box<dyn Fn() -> bool + Send>>,
    window: Option<UploadWindow>,
    part_count: usize,
) -> Body {
    let width = data.len() / part_count;
    let parts: Vec<_> = (0..part_count)
        .map(|index| {
            let start = index * width;
            let end = if index == part_count - 1 {
                data.len()
            } else {
                start + width
            };
            Part {
                start: start as u64,
                end: end as u64,
                digest: Sha256::digest(&data[start..end]).into(),
            }
        })
        .collect();
    let (session, body) = Session::with_window(parts, data.len() as u64, window).unwrap();
    // Each range can be active independently, and the earliest is started
    // last. Use slices of the original receive pages across record boundaries.
    let mut abort = abort_after_write;
    for index in (0..part_count).rev() {
        let claim = session.claim(index).unwrap();
        let part = session.parts[index].clone();
        let mut bytes = data.slice(part.start as usize..part.end as usize);
        let data_byte = bytes[0];
        let frames = std::iter::from_fn(move || {
            (!bytes.is_empty()).then(|| Ok::<_, io::Error>(bytes.split_to(65539.min(bytes.len()))))
        });
        let part_body = Body::from_stream(futures_util::stream::iter(frames));
        let abort = if index == 1 { abort.take() } else { None };
        tokio::spawn(async move {
            if let Some(written) = abort {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                while !written() {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "simulated WRITE did not start before gap"
                    );
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                // Fail after the lane handed off a prefix, when replaying it
                // would duplicate bytes in the existing whole-object stream.
                let interrupted = Body::from_stream(futures_util::stream::iter([
                    Ok(Bytes::copy_from_slice(&[data_byte])),
                    Err(io::Error::from(io::ErrorKind::ConnectionReset)),
                ]));
                let _ = receive(claim, interrupted, part).await;
                return;
            }
            if index == 0 {
                tokio::task::yield_now().await;
            }
            let _ = receive(claim, part_body, part).await;
        });
    }
    body
}

#[cfg(test)]
pub(crate) fn fixture_range_reader_with_abort(
    data: Vec<u8>,
    abort_after_write: Box<dyn Fn() -> bool + Send>,
) -> (Box<dyn std::io::Read + Send>, std::thread::JoinHandle<()>) {
    use crate::daemon::executor::write_queue::WriteBody;
    let (body, sender) = WriteBody::stream();
    let producer = std::thread::spawn(move || {
        let size = data.len() as u64;
        let digest = Sha256::digest(&data).into();
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async move {
                let stream = fixture_range_body_with_abort(
                    data.into(),
                    Some(abort_after_write),
                    None,
                    MAX_PARTS,
                );
                assert!(
                    crate::daemon::http::receive_stream(
                        stream,
                        sender,
                        size,
                        digest,
                        Duration::from_secs(30)
                    )
                    .await
                    .is_err()
                );
            });
    });
    let crate::daemon::media_write::UploadSource::Direct(direct) = body.media_source() else {
        unreachable!()
    };
    (direct.open().unwrap(), producer)
}
