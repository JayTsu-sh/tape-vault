//! 本地测试的就绪探针，与 VIP 共用运行许可判定。
use std::sync::Arc;

use axum::{Router, response::Response};
use serde_json::json;

use super::control::bootstrap::json_response;
use super::serve_router;
use crate::daemon::runtime::{RuntimeContext, ready_owner};

fn ready_response(ctx: &RuntimeContext) -> Response {
    let s = ctx.status.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let owner = s.executor.as_ref();
    let ready = ready_owner(&s, &ctx.files).is_some();
    json_response(
        if ready { 200 } else { 503 },
        json!({
            "ready": ready, "id": s.id,
            "owner": owner.map(|e| e.node), "round": owner.map(|e| e.round),
            "shutting_down": s.shutting_down,
            "vips": s.vips.iter().map(|(a,r)| json!({"address":a.to_string(),"token":r.token,"holder":r.holder.as_ref().map(|h|json!({"node":h.node,"round":h.round}))})).collect::<Vec<_>>(),
        }),
    )
}

pub(in crate::daemon) fn serve(listen: &str, ctx: Arc<RuntimeContext>) -> std::io::Result<()> {
    serve_router(
        listen,
        Router::new().route(
            "/readyz",
            axum::routing::get(move || {
                let ctx = ctx.clone();
                async move { ready_response(&ctx) }
            }),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::{
        file_service::FileService,
        node::RaftNodeStatus,
        permission::{Permission, Phase},
        state::Executor,
    };
    use serde_json::Value;
    use std::collections::HashMap;
    use std::sync::{Mutex, mpsc::channel};
    use std::thread;
    use std::time::{Duration, Instant};

    fn readiness(ctx: &RuntimeContext) -> (u16, Value) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let response = ready_response(ctx);
            let status = response.status().as_u16();
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            (status, serde_json::from_slice(&body).unwrap())
        })
    }

    #[test]
    fn readiness_requires_a_recovered_local_owner_and_live_serving_permission() {
        let dir = std::env::temp_dir().join(format!("http-ready-{}", uuid::Uuid::new_v4()));
        let files = FileService::new(dir.clone()).unwrap();
        let (exec, _exec_rx) = channel();
        let (node, _node_rx) = channel();
        let ctx = RuntimeContext {
            files: files.clone(),
            status: Arc::new(Mutex::new(RaftNodeStatus::default())),
            exec: Mutex::new(exec),
            node: Mutex::new(node),
            client_addrs: HashMap::new(),
            wait_timeout: Duration::from_secs(1),
        };
        assert_eq!(readiness(&ctx).0, 503, "启动阶段不可就绪");
        {
            let mut s = ctx.status.lock().unwrap();
            s.id = 1;
            s.leader = 3;
            s.role = "Follower".into();
            s.executor = Some(Executor {
                node: 1,
                term: 1,
                round: 4,
                fenced: true,
            });
            s.executor_ready = true;
        }
        assert_eq!(readiness(&ctx).0, 503, "未绑定许可的旧协议不可持有 VIP");
        let permission = Arc::new(Permission::default());
        files.set_permission(permission.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        for phase in [Phase::Fencing, Phase::Execution] {
            assert!(permission.renew(4, phase, deadline));
            assert_eq!(readiness(&ctx).0, 503, "隔离/恢复阶段不可就绪");
        }
        assert!(permission.renew(4, Phase::Serving, deadline));
        let (code, body) = readiness(&ctx);
        assert_eq!(code, 200, "follower owner 即使没有可写磁带也应就绪");
        assert_eq!(body["ready"], true);
        assert_eq!(body["owner"], 1);
        assert_eq!(body["round"], 4);
        {
            ctx.status.lock().unwrap().executor_ready = false;
        }
        assert_eq!(readiness(&ctx).0, 503);
        ctx.status.lock().unwrap().executor_ready = true;
        ctx.status.lock().unwrap().executor.as_mut().unwrap().fenced = false;
        assert_eq!(readiness(&ctx).0, 503);
        ctx.status.lock().unwrap().executor.as_mut().unwrap().fenced = true;
        ctx.status.lock().unwrap().shutting_down = true;
        assert_eq!(readiness(&ctx).0, 503, "停机收尾仍有许可，但不应持有 VIP");
        ctx.status.lock().unwrap().shutting_down = false;
        ctx.status.lock().unwrap().id = 3;
        ctx.status.lock().unwrap().role = "Leader".into();
        assert_eq!(readiness(&ctx).0, 503, "控制 Leader 不等于设备 owner");
        ctx.status.lock().unwrap().id = 1;
        ctx.status.lock().unwrap().executor.as_mut().unwrap().round = 5;
        assert_eq!(readiness(&ctx).0, 503, "旧轮次许可不能授权新 owner");
        ctx.status.lock().unwrap().executor.as_mut().unwrap().round = 4;
        permission.close(4);
        assert_eq!(readiness(&ctx).0, 503, "关闭许可立即反映到 HTTP");
        assert!(permission.renew(
            5,
            Phase::Serving,
            Instant::now() + Duration::from_millis(30)
        ));
        ctx.status.lock().unwrap().executor.as_mut().unwrap().round = 5;
        assert_eq!(readiness(&ctx).0, 200);
        thread::sleep(Duration::from_millis(40));
        assert_eq!(readiness(&ctx).0, 503, "状态快照未刷新也不能延长许可");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
