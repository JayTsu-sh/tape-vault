//! Native replica reads pin a verified catalog copy to one fenced drive.
use super::{
    replica_files::{file_version, forward, try_member_permit, with_version},
    *,
};
use crate::daemon::drive_read::{DriveReadRouting, LoadedDriveReader};
use crate::daemon::executor::LoadedRead;
use crate::managed_catalog::{DriveReadOwner, ReplicaFile, ReplicaRead};
use axum::http::HeaderMap;
use std::time::Duration;
use uuid::Uuid;

pub(super) const TARGET: &str = "x-tapers-native-replica-drive";

struct ReadRequest<'a, F> {
    ctx: &'a Context,
    version: String,
    range: Option<&'a str>,
    forwarded: bool,
    target: Option<&'a axum::http::HeaderValue>,
    route: F,
}

pub(super) async fn read(
    ctx: &Context,
    drives: &[LoadedDriveReader],
    mut file: ReplicaFile,
    member: Option<Uuid>,
    headers: &HeaderMap,
    range: Option<&str>,
    route: impl Fn(Uuid) -> String,
) -> Response {
    let forwarded = headers.contains_key("x-tapers-forwarded");
    let target = headers.get(TARGET);
    if forwarded && (member.is_none() || headers.get_all(TARGET).iter().count() != 1) {
        return unavailable("副本读取需要唯一原转发目标");
    }
    let request = ReadRequest {
        ctx,
        version: file_version(&file.info),
        range,
        forwarded,
        target,
        route,
    };

    file.copies
        .retain(|copy| member.is_none_or(|pool| pool == copy.pool));
    let mut cold = None;
    for selection in file.copies {
        if !drives.iter().any(|drive| drive.library == selection.serial) {
            continue;
        }
        let Some(&route) = ctx.routes.get(&selection.serial) else {
            continue;
        };
        if ctx
            .catalog
            .drive_ha_admitting(&selection.serial, route)
            .await
            .is_err()
        {
            continue;
        }
        let volume = match ctx.catalog.replica_read_volume(&selection, route).await {
            Ok(volume) => volume,
            Err(error) => {
                log::debug!("副本 {} 暂不可读：{error}", selection.pool);
                continue;
            }
        };
        let routing = DriveReadRouting {
            catalog: &ctx.catalog,
            serial: &selection.serial,
            route,
            drives,
        };
        match routing.loaded_target(volume).await {
            Ok(Some((drive, owner))) => {
                let Some(permit) = try_member_permit(ctx) else {
                    return unavailable("http_busy");
                };
                let response = request.dispatch(selection, drive, owner, permit).await;
                if verified(&response, &request.version) || forwarded {
                    return response;
                }
            }
            Ok(None) if !forwarded && cold.is_none() => cold = Some((selection, volume, route)),
            Ok(None) => {}
            Err(error) => log::debug!("副本 {} 无可用驱动器：{error:?}", selection.pool),
        }
    }
    if forwarded {
        return unavailable("原副本驱动器不可用");
    }
    let Some((selection, volume, route)) = cold else {
        return unavailable("没有可用的已验证副本驱动器");
    };
    let Some(permit) = try_member_permit(ctx) else {
        return unavailable("http_busy");
    };
    let routing = DriveReadRouting {
        catalog: &ctx.catalog,
        serial: &selection.serial,
        route,
        drives,
    };
    match routing
        .wait_for_recall(
            selection.pool,
            volume,
            None,
            Duration::from_secs(600),
            ctx.upload_budget.is_some(),
        )
        .await
    {
        Ok((drive, owner)) => request.dispatch(selection, drive, owner, permit).await,
        Err(error) => {
            log::debug!("副本 {} 召回失败：{error:?}", selection.pool);
            unavailable("副本装载未确认")
        }
    }
}

fn verified(response: &Response, version: &str) -> bool {
    matches!(response.status().as_u16(), 200 | 206 | 416)
        && response
            .headers()
            .get("x-tapers-file-version")
            .is_some_and(|value| value == version)
}

impl<F: Fn(Uuid) -> String> ReadRequest<'_, F> {
    async fn dispatch(
        &self,
        selection: ReplicaRead,
        drive: &LoadedDriveReader,
        owner: DriveReadOwner,
        permit: OwnedSemaphorePermit,
    ) -> Response {
        let node = u64::from(owner.claim.node);
        let Ok(local) = drive.ready_node(&owner) else {
            return unavailable("原副本驱动器 owner 正在恢复");
        };
        let target = format!(
            "{}/{}/{}/{}/{}/{}",
            drive.drive, node, owner.claim.round, owner.volume, selection.pool, self.version
        );
        if self.forwarded
            && (local != node
                || self
                    .target
                    .is_none_or(|value| value.as_bytes() != target.as_bytes()))
        {
            return unavailable("转发期间副本驱动器、卷或版本已变化");
        }
        if local == node {
            if drive
                .context
                .files
                .serving_deadline(owner.claim.round)
                .is_none()
            {
                return unavailable("原副本驱动器多数派许可已变化");
            }
            let response = read_loaded_content(
                drive.context.clone(),
                owner,
                LoadedRead::Replica(Box::new(selection)),
                self.range.map(str::to_owned),
                permit,
            )
            .await;
            return if matches!(response.status().as_u16(), 200 | 206 | 416) {
                with_version(response, &self.version)
            } else {
                response
            };
        }
        let Some(address) = self
            .ctx
            .owner
            .as_ref()
            .and_then(|runtime| runtime.peers.get(&node))
        else {
            return unavailable("未配置目标副本驱动器 owner 的 HTTP 地址");
        };
        let mut next = Request::builder()
            .uri((self.route)(selection.pool))
            .header(TARGET, target);
        if let Some(range) = self.range {
            next = next.header(header::RANGE, range);
        }
        let next = next.body(Body::empty()).expect("internal replica read URI");
        let response = forward(
            next,
            address,
            permit,
            &selection.serial,
            drive.context.wait_timeout,
        )
        .await;
        if matches!(response.status().as_u16(), 200 | 206 | 416)
            && !verified(&response, &self.version)
        {
            return unavailable("副本转发回执缺少原文件版本");
        }
        response
    }
}
