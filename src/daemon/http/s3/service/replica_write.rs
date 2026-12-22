//! S3 groups member writes; both HTTP protocols use the same drive execution.
use super::*;
use crate::daemon::application::replica_member::{
    Destination, Member, MemberError, MemberWriter, RecallPolicy,
};
use crate::daemon::http::replica_write::{
    self as member_http, forwarded_destination, pin_destination,
};

fn member_writer(s: &FdbS3) -> MemberWriter<'_> {
    MemberWriter::new(
        &s.catalog,
        &s.routes,
        &s.loaded_drives,
        s.storage,
        s.gateway.wait_timeout,
    )
}

fn member_error(error: MemberError) -> S3Error {
    match error {
        MemberError::Catalog(error) => catalog_error(error),
        MemberError::Invalid(detail) | MemberError::Unavailable(detail) => unavailable(detail),
        MemberError::Indeterminate => unconfirmed(),
    }
}

async fn choose_destination(
    s: &FdbS3,
    member: Member,
    rotate: bool,
) -> S3Result<Option<Destination<'_>>> {
    let writer = member_writer(s);
    let Some(upload) = writer.pending_upload(member).await.map_err(member_error)? else {
        return Ok(None);
    };
    if upload.attempt_pending {
        return Err(unavailable("原成员写带等待确认"));
    }
    let recall = if !s.recalls.contains(&upload.serial) {
        RecallPolicy::LoadedOnly
    } else if rotate {
        RecallPolicy::RotateWriter
    } else {
        RecallPolicy::IdleDrive
    };
    writer
        .choose_destination(&upload, recall)
        .await
        .map_err(member_error)
}

async fn submit_local(
    s: &FdbS3,
    member: Member,
    dest: Destination<'_>,
    req: Request,
) -> S3Result<()> {
    let permit = member_permit(s)?;
    member_http::write_member(&member_writer(s), member, dest, req, permit)
        .await
        .map_err(member_error)
}

fn member_permit(s: &FdbS3) -> S3Result<OwnedSemaphorePermit> {
    s.member_requests
        .clone()
        .try_acquire_owned()
        .map_err(|_| unavailable("副本写入并发已达上限"))
}

pub(super) async fn write_members(
    s: &FdbS3,
    parent: Uuid,
    archive: Uuid,
    pools: &[Uuid],
    staged: &write::StagedUpload,
    permit: Arc<OwnedSemaphorePermit>,
) -> bool {
    let mut timed_out = false;
    for wave in pools.chunks(2) {
        let mut ready = Vec::new();
        let mut waiting = Vec::new();
        for pool in wave {
            let member = Member {
                parent,
                archive,
                pool: *pool,
            };
            match choose_destination(s, member, false).await {
                Ok(Some(destination)) => ready.push((member, destination)),
                Ok(None) => waiting.push(member),
                Err(error) => timed_out |= error.status == 504,
            }
        }
        let mut ready = ready.into_iter();
        if let Some((member, destination)) = ready.next() {
            let first = send_member(s, member, destination, staged, permit.clone());
            if let Some((member, destination)) = ready.next() {
                let (left, right) = tokio::join!(
                    first,
                    send_member(s, member, destination, staged, permit.clone()),
                );
                timed_out |= left || right;
            } else {
                timed_out |= first.await;
            }
        }
        for member in waiting {
            match choose_destination(s, member, true).await {
                Ok(Some(destination)) => {
                    timed_out |= send_member(s, member, destination, staged, permit.clone()).await
                }
                Ok(None) => {}
                Err(error) => timed_out |= error.status == 504,
            }
        }
    }
    timed_out
}

async fn send_member(
    s: &FdbS3,
    member: Member,
    destination: Destination<'_>,
    staged: &write::StagedUpload,
    permit: Arc<OwnedSemaphorePermit>,
) -> bool {
    let submit = async {
        let node = ready_drive_node(destination.drive, &destination.owner)?;
        let mut req =
            replica::member_request(member.parent, member.archive, member.pool, staged).await?;
        if node == u64::from(destination.owner.claim.node) {
            return submit_local(s, member, destination, req).await;
        }
        let peer = s
            .peers
            .get(&u64::from(destination.owner.claim.node))
            .ok_or_else(|| unavailable("未配置副本写驱 S3 地址"))?;
        pin_destination(req.headers_mut(), &destination);
        let response = tokio::time::timeout(
            s.gateway.wait_timeout,
            crate::daemon::http::proxy::forward_request(
                req,
                peer,
                permit,
                &destination.drive.library,
            ),
        )
        .await
        .map_err(|_| unconfirmed())?;
        if response.status().as_u16() == 504 {
            return Err(unconfirmed());
        }
        Ok(())
    };
    match submit.await {
        Ok(()) => false,
        Err(error) => {
            log::debug!(
                "归档 {} 成员 {} 等待写入，HTTP {}",
                member.archive,
                member.pool,
                error.status
            );
            error.status == 504
        }
    }
}

pub(super) async fn forwarded_member(
    State(mut s): State<FdbS3>,
    axum::extract::Path((parent, archive, pool)): axum::extract::Path<(Uuid, Uuid, Uuid)>,
    req: Request,
) -> Response {
    let result = async {
        if !req.headers().contains_key("x-tapers-forwarded") {
            return Err(unavailable("副本写驱入口需要原转发目标"));
        }
        let permit = member_permit(&s)?;
        s.refresh_replica_routes(parent).await?;
        s.refresh_devices(None);
        let member = Member {
            parent,
            archive,
            pool,
        };
        let Some(upload) = member_writer(&s)
            .pending_upload(member)
            .await
            .map_err(member_error)?
        else {
            return Ok(());
        };
        let dest = forwarded_destination(&member_writer(&s), &upload, req.headers())
            .await
            .map_err(member_error)?;
        member_http::write_member(&member_writer(&s), member, dest, req, permit)
            .await
            .map_err(member_error)
    }
    .await;
    match result {
        Ok(()) => xml_response(200, "", true),
        Err(error) => error.response(false),
    }
}

fn unconfirmed() -> S3Error {
    S3Error::new(504, "RequestTimeout", "原副本写入结果待确认")
}
