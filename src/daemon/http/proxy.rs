//! 向已选定的节点转发一次请求，许可随上游响应体释放。
use std::time::Duration;

use axum::{
    extract::Request,
    http::{HeaderName, header},
    response::Response,
};
use hyper_util::rt::TokioIo;
use serde_json::json;

use super::{plain_json as response, with_permit};

pub(in crate::daemon::http) const FORWARDED_HEADER: &str = "x-tapers-forwarded";

/// 已选择目标的单次转发。调用方负责库作用域、环路检查与并发准入。
pub(in crate::daemon::http) async fn forward_request(
    mut req: Request,
    address: &str,
    permit: impl Send + Unpin + 'static,
    id: &str,
) -> Response {
    let read_only = req.method() == axum::http::Method::GET;
    strip_hop_headers(req.headers_mut());
    // 入口的 HTTP/1.1 连接已处理 100 Continue；owner 必须把它当作普通请求体。
    // 否则入口先发 100、owner 随后拒绝准入时，客户端会在发送正文中遇到断管。
    req.headers_mut().remove(header::EXPECT);
    req.headers_mut().insert(
        HeaderName::from_static(FORWARDED_HEADER),
        "1".parse().unwrap(),
    );
    let connection = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect(address),
    )
    .await;
    let stream = match connection {
        Ok(Ok(s)) => s,
        _ => {
            return response(
                503,
                json!({"error":"not_serving","detail":"无法连接目标带库节点，请稍后重试","library_id":id}),
            );
        }
    };
    let handshake = tokio::time::timeout(
        Duration::from_secs(5),
        hyper::client::conn::http1::handshake(TokioIo::new(stream)),
    )
    .await;
    let (mut sender, connection) = match handshake {
        Ok(Ok(c)) => c,
        _ => {
            return response(
                503,
                json!({"error":"not_serving","detail":"目标节点连接未就绪"}),
            );
        }
    };
    tokio::spawn(async move {
        let _ = connection.await;
    });
    // 一旦调用 send_request，写入可能已到达 owner。失败必须返回结果未定。
    match sender.send_request(req).await {
        Ok(mut upstream) => {
            strip_hop_headers(upstream.headers_mut());
            let (parts, body) = upstream.into_parts();
            Response::from_parts(parts, with_permit(body, permit))
        }
        Err(_) if read_only => response(
            503,
            json!({"error":"read_unavailable","detail":"读取转发中断，请稍后重试","library_id":id}),
        ),
        Err(_) => response(
            504,
            json!({"error":"indeterminate","status":"indeterminate","detail":"转发连接中断，操作结果未定；请查询后决定是否重发","library_id":id}),
        ),
    }
}

fn strip_hop_headers(headers: &mut axum::http::HeaderMap) {
    if let Some(connection) = headers
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
    {
        for field in connection.split(',').map(str::trim) {
            if let Ok(name) = HeaderName::from_bytes(field.as_bytes()) {
                headers.remove(name);
            }
        }
    }
    for name in [
        "connection",
        "proxy-connection",
        "keep-alive",
        "transfer-encoding",
        "te",
        "trailer",
        "upgrade",
    ] {
        headers.remove(name);
    }
}
