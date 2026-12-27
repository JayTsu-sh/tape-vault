//! HTTP 正文与转发目标的解析。成员执行由归档用例负责。
use axum::{
    extract::Request,
    http::{HeaderMap, header},
};
use tokio::sync::OwnedSemaphorePermit;

use super::upload::{receive, receive_stream};
use crate::daemon::application::replica_member::{
    Destination, Member, MemberError, MemberInput, MemberWriter,
};
use crate::managed_catalog::ReplicaUpload;

pub(super) const DIRECT: &str = "x-tapers-replica-direct";
pub(super) const DRIVE: &str = "x-tapers-write-drive";
const ROUND: &str = "x-tapers-write-drive-round";
const VOLUME: &str = "x-tapers-write-volume";

pub(super) fn pin_destination(headers: &mut HeaderMap, dest: &Destination<'_>) {
    headers.insert(DRIVE, dest.drive.drive.parse().expect("validated drive"));
    headers.insert(ROUND, dest.owner.claim.round.into());
    headers.insert(VOLUME, dest.owner.volume.to_string().parse().expect("UUID"));
}

pub(super) async fn forwarded_destination<'a>(
    writer: &MemberWriter<'a>,
    upload: &ReplicaUpload,
    headers: &HeaderMap,
) -> Result<Destination<'a>, MemberError> {
    let exact_header = |name| {
        if headers.get_all(name).iter().count() != 1 {
            return None;
        }
        headers.get(name).and_then(|value| value.to_str().ok())
    };
    let named =
        exact_header(DRIVE).ok_or_else(|| MemberError::Unavailable("缺少唯一原写驱".into()))?;
    writer
        .forwarded_destination(
            upload,
            named,
            exact_header(ROUND).and_then(|value| value.parse().ok()),
            exact_header(VOLUME).and_then(|value| value.parse().ok()),
        )
        .await
}

pub(super) async fn write_member(
    writer: &MemberWriter<'_>,
    member: Member,
    destination: Destination<'_>,
    request: Request,
    permit: OwnedSemaphorePermit,
) -> Result<(), MemberError> {
    let length = declared_size(&request);
    let direct = !cfg!(feature = "hardware-fault-tests")
        || request.headers().get_all(DIRECT).iter().count() == 1
            && request
                .headers()
                .get(DIRECT)
                .is_some_and(|value| value == "1");
    writer
        .write_member(
            member,
            destination,
            length,
            direct,
            move |input, size, digest, timeout| async move {
                match input {
                    MemberInput::Staged(file) => {
                        receive(request.into_body(), file, size, digest, timeout)
                            .await
                            .map(Some)
                    }
                    MemberInput::Direct(sender) => {
                        receive_stream(request.into_body(), sender, size, digest, timeout)
                            .await
                            .map(|_| None)
                    }
                }
            },
            permit,
        )
        .await
}

pub(super) fn valid_body_headers(request: &Request, size: u64) -> bool {
    declared_size(request) == Some(size)
}

fn declared_size(request: &Request) -> Option<u64> {
    let headers = request.headers();
    if headers.get_all(header::CONTENT_LENGTH).iter().count() != 1
        || headers.contains_key(header::TRANSFER_ENCODING)
        || headers.contains_key(header::RANGE)
        || headers.contains_key(header::CONTENT_RANGE)
        || request.uri().query().is_some()
    {
        return None;
    }
    headers[header::CONTENT_LENGTH].to_str().ok()?.parse().ok()
}
