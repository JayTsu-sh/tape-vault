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
    recall: RecallPolicy,
) -> S3Result<Option<Destination<'_>>> {
    let writer = member_writer(s);
    let Some(upload) = writer.pending_upload(member).await.map_err(member_error)? else {
        return Ok(None);
    };
    if upload.attempt_pending {
        return Err(unavailable("原成员写带等待确认"));
    }
    let recall = if s.recalls.contains(&upload.serial) {
        recall
    } else {
        RecallPolicy::LoadedOnly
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
            match choose_destination(s, member, RecallPolicy::IdleDrive).await {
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
            match choose_destination(s, member, RecallPolicy::RotateWriter).await {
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
    let Ok(req) = replica::member_request(member.parent, member.archive, member.pool, staged).await
    else {
        return false;
    };
    send_request(s, member, destination, req, permit).await
}

async fn send_request(
    s: &FdbS3,
    member: Member,
    destination: Destination<'_>,
    mut req: Request,
    permit: Arc<OwnedSemaphorePermit>,
) -> bool {
    let submit = async {
        let node = ready_drive_node(destination.drive, &destination.owner)?;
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

type MemberSender = tokio::sync::mpsc::Sender<bytes::Bytes>;

fn member_stream() -> (MemberSender, Body) {
    let (tx, rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(2);
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|data| (Ok::<_, std::io::Error>(data), rx))
    });
    (tx, Body::from_stream(stream))
}

async fn fanout_records(input: write::DirectUpload, members: Vec<MemberSender>) -> S3Result<()> {
    let members = &members;
    input
        .pump_records(move |block| async move {
            for frame in block.into_frames() {
                // A failed member cannot prevent the remaining original members
                // from receiving their verified body. The parent still needs
                // independent durable receipts from every member.
                futures_util::future::join_all(
                    members.iter().map(|sender| sender.send(frame.clone())),
                )
                .await;
            }
            Ok(())
        })
        .await
}

/// Share one bounded body stream across the pending original members when
/// their drives are independent. A shared drive needs a rewindable source.
pub(super) async fn stream_members(
    s: &FdbS3,
    parent: Uuid,
    archive: Uuid,
    pools: &[Uuid],
    input: write::DirectUpload,
    permit: Arc<OwnedSemaphorePermit>,
) -> S3Result<Result<bool, write::DirectUpload>> {
    let mut ready = Vec::new();
    for pool in pools {
        let member = Member {
            parent,
            archive,
            pool: *pool,
        };
        let Ok(Some(destination)) = choose_destination(s, member, RecallPolicy::IdleDrive).await
        else {
            return Ok(Err(input));
        };
        if ready.iter().any(|(_, other): &(Member, Destination<'_>)| {
            destination.drive.library == other.drive.library
                && destination.drive.drive == other.drive.drive
        }) {
            return Ok(Err(input));
        }
        ready.push((member, destination));
    }
    let length = input.length();
    let mut senders = Vec::new();
    let mut requests = Vec::new();
    // An invalid empty upload has no final record to withhold. Verify its
    // complete HTTP checksum contract before allowing metadata publication.
    let pump = if length == 0 {
        tokio::time::timeout(s.gateway.wait_timeout, fanout_records(input, Vec::new()))
            .await
            .map_err(|_| unconfirmed())??;
        None
    } else {
        Some(input)
    };
    for (member, destination) in ready {
        let body = if length == 0 {
            Body::empty()
        } else {
            let (sender, body) = member_stream();
            senders.push(sender);
            body
        };
        #[allow(unused_mut)]
        let mut req = replica::member_request_with_body(parent, archive, member.pool, length, body);
        #[cfg(feature = "hardware-fault-tests")]
        if length != 0
            && length.is_multiple_of(crate::tape::commands::BATCH_RECORD_BYTES as u64)
            && crate::daemon::media_write::deferred_put_name_selected(
                destination.owner.volume,
                format!(".tapers-replica-{parent}-{archive}").as_bytes(),
            )
        {
            req.headers_mut()
                .insert(member_http::DIRECT, "1".parse().expect("direct marker"));
        }
        requests.push(send_request(s, member, destination, req, permit.clone()));
    }
    let timed_out = complete_fanout(
        s.gateway.wait_timeout,
        async {
            if let Some(input) = pump {
                fanout_records(input, senders).await?;
            }
            Ok(())
        },
        async {
            futures_util::future::join_all(requests)
                .await
                .into_iter()
                .any(|timed_out| timed_out)
        },
    )
    .await?;
    log::debug!("归档 {archive} 副本共用已验证的流式正文 length={length}");
    Ok(Ok(timed_out))
}

async fn complete_fanout(
    timeout: std::time::Duration,
    pump: impl std::future::Future<Output = S3Result<()>>,
    members: impl std::future::Future<Output = bool>,
) -> S3Result<bool> {
    let (_, timed_out) = tokio::time::timeout(timeout, async {
        tokio::try_join!(pump, async { Ok(members.await) })
    })
    .await
    .map_err(|_| unconfirmed())??;
    Ok(timed_out)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn replica_fanout_releases_final_record_only_after_verified_eof() {
        let block = crate::tape::commands::BATCH_RECORD_BYTES;
        let source = vec![0x5a; 2 * block + 17];
        let digest = Sha256::digest(&source);
        let sha = digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        for valid in [true, false] {
            let mut data = source.clone();
            if !valid {
                data[0] ^= 1;
            }
            let req = Request::builder()
                .header(header::CONTENT_LENGTH, data.len())
                .header("x-amz-content-sha256", &sha)
                .body(Body::from(data))
                .unwrap();
            let Ok(input) = write::direct_request(req, source.len() as u64).unwrap() else {
                panic!("expected declared upload")
            };
            let (left_tx, left) = member_stream();
            let (right_tx, right) = member_stream();
            let (result, left, right) = tokio::join!(
                fanout_records(input, vec![left_tx, right_tx]),
                axum::body::to_bytes(left, source.len()),
                axum::body::to_bytes(right, source.len()),
            );
            let (left, right) = (left.unwrap(), right.unwrap());
            assert_eq!(left, right);
            if valid {
                result.unwrap();
                assert_eq!(left.as_ref(), source);
            } else {
                assert_eq!(result.unwrap_err().status, 400);
                assert_eq!(left.len(), 2 * block);
            }
        }
    }
    #[tokio::test]
    async fn replica_fanout_keeps_healthy_members_after_one_stops() {
        let source = vec![0x64; 2 * crate::tape::commands::BATCH_RECORD_BYTES + 19];
        let req = Request::builder()
            .header(header::CONTENT_LENGTH, source.len())
            .header(
                "x-amz-content-sha256",
                format!("{:x}", Sha256::digest(&source)),
            )
            .body(Body::from(source.clone()))
            .unwrap();
        let input = write::direct_request(req, source.len() as u64)
            .unwrap()
            .unwrap();
        let (failed, stopped) = member_stream();
        drop(stopped);
        let (first, left) = member_stream();
        let (second, right) = member_stream();
        let (result, left, right) = tokio::join!(
            fanout_records(input, vec![failed, first, second]),
            axum::body::to_bytes(left, source.len()),
            axum::body::to_bytes(right, source.len()),
        );
        result.unwrap();
        assert_eq!(left.unwrap().as_ref(), source);
        assert_eq!(right.unwrap().as_ref(), source);
    }

    #[tokio::test]
    async fn replica_fanout_member_spools_reject_incomplete_body_and_accept_verified_body() {
        use crate::daemon::http::upload::receive;
        use std::io::{Read, Seek};
        use std::time::Duration;
        let block = crate::tape::commands::BATCH_RECORD_BYTES;
        let data = vec![0x39; 3 * block];
        let digest: [u8; 32] = Sha256::digest(&data).into();
        let sha = digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let allocate = || {
            let path = std::env::temp_dir().join(format!("replica-fanout-test-{}", Uuid::new_v4()));
            let file = std::fs::OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            std::fs::remove_file(path).unwrap();
            file
        };
        for size in [data.len(), data.len() - 1, data.len() + 1] {
            let mut payload = data.clone();
            payload.resize(size, 0);
            let req = Request::builder()
                .header(header::CONTENT_LENGTH, data.len())
                .header("x-amz-content-sha256", &sha)
                .body(Body::from(payload))
                .unwrap();
            let Ok(input) = write::direct_request(req, data.len() as u64).unwrap() else {
                panic!("direct input")
            };
            let (left_tx, left) = member_stream();
            let (right_tx, right) = member_stream();
            let (result, left, right) = tokio::join!(
                fanout_records(input, vec![left_tx, right_tx]),
                receive(
                    left,
                    allocate(),
                    data.len() as u64,
                    digest,
                    Duration::from_secs(5)
                ),
                receive(
                    right,
                    allocate(),
                    data.len() as u64,
                    digest,
                    Duration::from_secs(5)
                ),
            );
            if size == data.len() {
                result.unwrap();
                for file in [left, right] {
                    let mut file = file.unwrap();
                    file.rewind().unwrap();
                    let mut bytes = Vec::new();
                    file.read_to_end(&mut bytes).unwrap();
                    assert_eq!(bytes, data);
                }
            } else {
                assert_eq!(result.unwrap_err().status, 400);
                assert!(matches!(left, Err(ReadError::Failed(_))));
                assert!(matches!(right, Err(ReadError::Failed(_))));
            }
        }
    }
    #[tokio::test]
    async fn replica_fanout_reports_definite_rejection_without_waiting_for_member_responses() {
        let block = crate::tape::commands::BATCH_RECORD_BYTES;
        let req = Request::builder()
            .header(header::CONTENT_LENGTH, block)
            .header("x-amz-content-sha256", "00".repeat(32))
            .body(Body::from(vec![0x5a; block]))
            .unwrap();
        let Ok(input) = write::direct_request(req, block as u64).unwrap() else {
            panic!("direct input")
        };
        let (left_tx, _left_body) = member_stream();
        let (right_tx, _right_body) = member_stream();
        let result = complete_fanout(
            std::time::Duration::from_secs(1),
            fanout_records(input, vec![left_tx, right_tx]),
            std::future::pending(),
        )
        .await;
        assert_eq!(result.unwrap_err().status, 400);
    }
}
