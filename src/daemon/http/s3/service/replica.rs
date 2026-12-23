//! S3 projection of the shared parent archive and verified read path.
use super::*;
use crate::daemon::http::catalog::replica_files::BASE;
use crate::managed_catalog::{ReplicaFile, ReplicaObjectMetadata, ReplicaRead};
use crate::replicated_pool::{ReplicatedArchive, inode};
use std::os::fd::AsRawFd;
use tokio_util::io::ReaderStream;

pub(super) const OPERATION: &str = "x-tapers-operation";

pub(super) async fn dispatch(
    s: &FdbS3,
    pool: Uuid,
    bucket: &str,
    key: &str,
    q: &BTreeMap<String, String>,
    req: Request,
    permit: OwnedSemaphorePermit,
) -> S3Result<Response> {
    let head = req.method() == "HEAD";
    if req.headers().contains_key(OPERATION) && req.method() != "PUT" {
        return Err(S3Error::new(
            400,
            "InvalidArgument",
            "归档操作 UUID 需要 PUT",
        ));
    }
    if req.method() == "DELETE"
        || q.contains_key("renameObject")
        || (req.method() == "PUT" && key.is_empty())
    {
        return Err(S3Error::new(
            501,
            "NotImplemented",
            "多副本池支持文件归档和读取",
        ));
    }
    if key.is_empty() {
        if head {
            return Ok(xml_response(200, "", true));
        }
        if q.contains_key("location") {
            if q.keys().any(|k| !matches!(k.as_str(), "location" | "x-id")) {
                return Err(S3Error::new(
                    400,
                    "InvalidArgument",
                    "location 不接受列举参数",
                ));
            }
            return Ok(xml_response(
                200,
                &format!("<LocationConstraint xmlns=\"{NS}\"/>"),
                false,
            ));
        }
        return list(s, None, pool, bucket, q).await;
    }
    if q.keys().any(|k| k != "x-id") {
        return Err(S3Error::new(
            501,
            "NotImplemented",
            "对象请求不支持此查询参数",
        ));
    }
    let path = object_path(key)?;
    if req.method() == "PUT" {
        let supplied_operation = header_text(req.headers(), OPERATION)?;
        let generated_operation = supplied_operation.is_none();
        let operation = supplied_operation
            .map(|value| {
                Uuid::parse_str(value)
                    .ok()
                    .filter(|id| !id.is_nil())
                    .ok_or_else(|| S3Error::new(400, "InvalidArgument", "归档操作 UUID 无效"))
            })
            .transpose()?
            .unwrap_or_else(Uuid::new_v4);
        let mut response = put(s, pool, path, operation, generated_operation, req, permit)
            .await
            .unwrap_or_else(|err| err.response(false));
        response
            .headers_mut()
            .insert(OPERATION, operation.to_string().parse().expect("UUID"));
        return Ok(response);
    }
    get(s, pool, &path, req, head, permit).await
}

fn archive_error(err: CatalogError) -> S3Error {
    match err.domain() {
        CatalogError::IdempotencyMismatch | CatalogError::PoolBusy | CatalogError::Invalid(_) => {
            S3Error::new(409, "OperationAborted", err.to_string())
        }
        _ => catalog_error(err),
    }
}

async fn put(
    s: &FdbS3,
    pool: Uuid,
    path: String,
    operation: Uuid,
    generated_operation: bool,
    req: Request,
    permit: OwnedSemaphorePermit,
) -> S3Result<Response> {
    let before = s
        .catalog
        .replica_archive_status(pool, operation, false, &s.routes)
        .await
        .map_err(archive_error)?;
    let new_operation = before.is_none();
    let id = inode(pool, &path);
    let previous = if let Some(job) = before {
        job["file_version"]
            .as_u64()
            .and_then(|n| n.checked_sub(1))
            .filter(|n| *n > 0)
    } else {
        let current = s
            .catalog
            .replica_file(pool, &path, Some(&s.routes))
            .await
            .map_err(catalog_error)?;
        if current
            .as_ref()
            .is_some_and(|file| file.info["kind"] != "file")
        {
            return Err(S3Error::new(
                409,
                "OperationAborted",
                "归档目标须为普通文件",
            ));
        }
        let version = current.and_then(|file| file.info["file_version"].as_u64());
        write::conditions(req.headers(), pool, version.map(|n| (id, n)))?;
        version
    };
    let if_match = header_text(req.headers(), "if-match")?.map(str::to_owned);
    let if_none_match = header_text(req.headers(), "if-none-match")?.map(str::to_owned);
    // An explicitly supplied operation can be replayed concurrently by
    // another gateway. Only a fresh gateway-generated identity may be
    // admitted before body verification and cancelled on a definite rejection.
    let direct = if new_operation && generated_operation {
        write::direct_request(req, s.storage.download_bytes)?
    } else {
        Err(req)
    };
    let (length, digest, checksum, saved, direct, staged) = match direct {
        Ok(input) => (
            input.length(),
            input.digest,
            input.checksum(),
            input.saved().clone(),
            Some(input),
            None,
        ),
        Err(req) => {
            let mut staged = write::stage(&s.gateway, s.storage, req).await?;
            (
                staged.length,
                staged.digest,
                staged.checksum,
                std::mem::take(&mut staged.saved),
                None,
                Some(staged),
            )
        }
    };
    let input = ReplicatedArchive {
        operation,
        path,
        previous,
        size: length,
        sha256: digest,
    };
    let object = ReplicaObjectMetadata {
        headers: saved,
        if_match,
        if_none_match,
    };
    let job = s
        .catalog
        .admit_replica_object(pool, &input, Some(&object), &s.routes)
        .await
        .map_err(archive_error)?;
    let members = if job["status"] == "waiting" {
        job["members"]
            .as_array()
            .expect("archive members")
            .iter()
            .filter(|member| member["commit"].is_null())
            .map(|member| {
                Uuid::parse_str(member["pool_id"].as_str().expect("member id"))
                    .expect("catalog UUID")
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let permit = Arc::new(permit);
    let staged = if let Some(direct) = direct {
        match replica_write::stream_members(s, pool, operation, &members, direct, permit.clone())
            .await
        {
            Ok(Ok(timed_out)) => Ok(timed_out),
            Ok(Err(direct)) => {
                match write::stage(&s.gateway, s.storage, direct.into_request()).await {
                    Ok(staged) => Err(staged),
                    Err(error) => {
                        return Err(cancel_rejected_upload(s, pool, operation, error).await);
                    }
                }
            }
            Err(error) if error.status == 400 => {
                return Err(cancel_rejected_upload(s, pool, operation, error).await);
            }
            Err(error) => return Err(error),
        }
    } else {
        Err(staged.expect("staged upload"))
    };
    let timed_out = match staged {
        Ok(timed_out) => timed_out,
        Err(staged) => {
            replica_write::write_members(s, pool, operation, &members, &staged, permit).await
        }
    };
    let job = s
        .catalog
        .replica_archive_status(pool, operation, false, &s.routes)
        .await
        .map_err(archive_error)?
        .ok_or_else(|| unavailable("原归档回执暂不可用"))?;
    match job["status"].as_str() {
        Some("committed")
            if job["members"].as_array().is_some_and(|members| {
                !members.is_empty() && members.iter().all(|member| !member["commit"].is_null())
            }) => {}
        Some("cancelled" | "cancelling") => {
            return Err(S3Error::new(
                409,
                "OperationAborted",
                "原归档正在取消或已经取消",
            ));
        }
        _ if timed_out => {
            return Err(S3Error::new(
                504,
                "RequestTimeout",
                "原归档结果未知，请查询或重试原操作",
            ));
        }
        _ => return Err(unavailable("原归档等待副本，请查询或重试原操作")),
    }
    let version = job["file_version"].as_u64().expect("catalog version");
    let mut response = xml_response(200, "", true);
    response
        .headers_mut()
        .insert(header::ETAG, tag(pool, id, version).parse().expect("ETag"));
    if let Some((name, value)) = checksum.header() {
        response
            .headers_mut()
            .insert(name, value.parse().expect("checksum"));
    }
    Ok(response)
}

// The verifier has rejected the body before exposing the final record to
// either member, or the untouched fallback has failed before dispatch.
// A direct member may already have a partial original attempt. The catalog
// must confirm cancellation, including all such attempts, before returning 400.
async fn cancel_rejected_upload(s: &FdbS3, pool: Uuid, operation: Uuid, error: S3Error) -> S3Error {
    match s
        .catalog
        .replica_archive_status(pool, operation, true, &s.routes)
        .await
    {
        Ok(Some(job)) if job["status"] == "cancelled" => error,
        _ => S3Error::new(
            504,
            "RequestTimeout",
            "无效正文的原归档取消待确认，请查询原操作",
        ),
    }
}

pub(super) async fn member_request(
    pool: Uuid,
    operation: Uuid,
    member: Uuid,
    staged: &write::StagedUpload,
) -> S3Result<Request> {
    // Each child reads the complete spool from its own offset.
    let source = tokio::fs::File::open(format!("/proc/self/fd/{}", staged.file.as_raw_fd()))
        .await
        .map_err(|err| unavailable(err.to_string()))?;
    Ok(member_request_with_body(
        pool,
        operation,
        member,
        staged.length,
        Body::from_stream(ReaderStream::new(source)),
    ))
}

pub(super) fn member_request_with_body(
    pool: Uuid,
    operation: Uuid,
    member: Uuid,
    length: u64,
    body: Body,
) -> Request {
    Request::builder()
        .method("PUT")
        .uri(format!(
            "{BASE}/{pool}/archives/{operation}/members/{member}"
        ))
        .header(header::CONTENT_LENGTH, length)
        .body(body)
        .expect("native archive request")
}

const REPLICA_MEMBER: &str = "x-tapers-loaded-replica";
const REPLICA_VERSION: &str = "x-tapers-loaded-replica-version";
const REPLICA_ROUND: &str = "x-tapers-loaded-drive-round";

async fn read_drive_replica(
    s: &FdbS3,
    request: &axum::http::request::Parts,
    file: ReplicaFile,
    range: Option<&str>,
    permit: Arc<OwnedSemaphorePermit>,
) -> S3Result<Response> {
    let forwarded = request.headers.contains_key("x-tapers-forwarded");
    let version = file.info["file_version"]
        .as_u64()
        .expect("catalog version")
        .to_string();
    let member = if forwarded {
        if header_text(&request.headers, REPLICA_VERSION)? != Some(version.as_str()) {
            return Err(unavailable("转发期间已发布的多副本版本改变"));
        }
        Some(
            header_text(&request.headers, REPLICA_MEMBER)?
                .and_then(|value| Uuid::parse_str(value).ok())
                .ok_or_else(|| unavailable("转发缺少原副本成员"))?,
        )
    } else {
        None
    };
    let mut cold = Vec::new();
    for selection in file
        .copies
        .iter()
        .filter(|copy| member.is_none_or(|p| p == copy.pool))
    {
        if !s
            .loaded_drives
            .iter()
            .any(|drive| drive.library == selection.serial)
        {
            continue;
        }
        let Some(&route) = s.routes.get(&selection.serial) else {
            continue;
        };
        if s.catalog
            .drive_ha_admitting(&selection.serial, route)
            .await
            .is_err()
        {
            continue;
        }
        let volume = match s.catalog.replica_read_volume(selection, route).await {
            Ok(volume) => volume,
            Err(error) => {
                log::debug!("副本 {} 暂不可读：{error}", selection.pool);
                continue;
            }
        };
        let target = match loaded_target(s, &selection.serial, volume).await {
            Ok(target) => target,
            Err(error) => {
                log::debug!("副本 {} 无法确认已装驱动器：{error:?}", selection.pool);
                continue;
            }
        };
        if let Some((drive, owner)) = target {
            if let Ok(response) = dispatch_drive_replica(
                s,
                request,
                selection,
                drive,
                owner,
                &version,
                range,
                permit.clone(),
            )
            .await
                && matches!(response.status().as_u16(), 200 | 206)
            {
                return Ok(response);
            }
        } else if !forwarded && s.recalls.contains(&selection.serial) {
            cold.push((selection, volume));
        }
    }
    if forwarded {
        return Err(unavailable("原副本驱动器不可用"));
    }
    let deadline = tokio::time::Instant::now() + s.gateway.wait_timeout;
    for (selection, volume) in cold {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(unavailable("副本读取超时"));
        }
        let Ok((drive, owner)) = read_routing(s, &selection.serial)
            .wait_for_recall(selection.pool, volume, None, remaining, s.drive_writes)
            .await
        else {
            continue;
        };
        let result = tokio::time::timeout_at(
            deadline,
            dispatch_drive_replica(
                s,
                request,
                selection,
                drive,
                owner,
                &version,
                range,
                permit.clone(),
            ),
        )
        .await;
        match result {
            Ok(Ok(response)) if matches!(response.status().as_u16(), 200 | 206) => {
                return Ok(response);
            }
            Err(_) => return Err(unavailable("副本读取超时")),
            _ => {}
        }
    }
    Err(unavailable("没有可用的已验证副本驱动器"))
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_drive_replica(
    s: &FdbS3,
    request: &axum::http::request::Parts,
    selection: &ReplicaRead,
    drive: &DriveHandle,
    owner: DriveReadOwner,
    version: &str,
    range: Option<&str>,
    permit: Arc<OwnedSemaphorePermit>,
) -> S3Result<Response> {
    let local = ready_drive_node(drive, &owner)?;
    let round = owner.claim.round.to_string();
    let forwarded = request.headers.contains_key("x-tapers-forwarded");
    if forwarded
        && (local != u64::from(owner.claim.node)
            || header_text(&request.headers, REPLICA_ROUND)? != Some(round.as_str()))
    {
        return Err(unavailable("转发期间副本驱动器 owner 已变化"));
    }
    if local == u64::from(owner.claim.node) {
        use crate::daemon::media_read::range::{MAX_RANGE_BYTES, StreamReadRequest};
        let stream = match range {
            None => Some(StreamReadRequest::Whole {
                object: None,
                length: selection.size,
            }),
            Some(range) => download::parse_range(range, selection.size)
                .and_then(Result::ok)
                .filter(|(start, end)| end - start <= MAX_RANGE_BYTES)
                .map(|(start, end)| StreamReadRequest::S3Range { start, end }),
        };
        if let Some(stream) = stream
            && let Some(response) = crate::daemon::http::drive_download::stream_loaded_content(
                &drive.context,
                &owner,
                crate::daemon::executor::LoadedRead::Replica(Box::new(selection.clone())),
                stream,
                None,
                selection.size,
                permit.clone(),
            )
            .await
        {
            return Ok(response);
        }
        return Ok(crate::daemon::http::drive_download::read_loaded_content(
            drive.context.clone(),
            owner,
            crate::daemon::executor::LoadedRead::Replica(Box::new(selection.clone())),
            range.map(str::to_owned),
            permit,
        )
        .await);
    }
    let address = s
        .peers
        .get(&u64::from(owner.claim.node))
        .ok_or_else(|| unavailable("未配置副本驱动器 owner S3 地址"))?;
    let mut next = Request::new(Body::empty());
    *next.uri_mut() = request.uri.clone();
    *next.headers_mut() = request.headers.clone();
    for name in [
        header::CONTENT_LENGTH,
        header::TRANSFER_ENCODING,
        header::CONNECTION,
    ] {
        next.headers_mut().remove(name);
    }
    next.headers_mut().insert(
        REPLICA_MEMBER,
        selection.pool.to_string().parse().expect("UUID"),
    );
    next.headers_mut()
        .insert(REPLICA_VERSION, version.parse().expect("数字版本"));
    next.headers_mut()
        .insert(REPLICA_ROUND, round.parse().expect("数字代次"));
    tokio::time::timeout(
        drive.context.wait_timeout,
        crate::daemon::http::proxy::forward_request(next, address, permit, "s3-fdb"),
    )
    .await
    .map_err(|_| unavailable("副本驱动器转发超时"))
}

async fn get(
    s: &FdbS3,
    pool: Uuid,
    path: &str,
    request: Request,
    head: bool,
    permit: OwnedSemaphorePermit,
) -> S3Result<Response> {
    let (request, _) = request.into_parts();
    let headers = &request.headers;
    for name in [
        header::RANGE,
        header::IF_MATCH,
        header::IF_NONE_MATCH,
        header::IF_MODIFIED_SINCE,
        header::IF_UNMODIFIED_SINCE,
    ] {
        if headers.get_all(name).iter().count() > 1 {
            return Err(S3Error::new(
                400,
                "InvalidArgument",
                "条件或 Range 请求头重复",
            ));
        }
    }
    let checksum_mode = header_text(headers, "x-amz-checksum-mode")?;
    if checksum_mode.is_some_and(|v| v != "ENABLED") {
        return Err(S3Error::new(
            400,
            "InvalidArgument",
            "checksum-mode 须为 ENABLED",
        ));
    }
    let file = s
        .catalog
        .replica_file(pool, path, Some(&s.routes))
        .await
        .map_err(catalog_error)?
        .filter(|file| file.info["kind"] == "file")
        .ok_or_else(|| S3Error::new(404, "NoSuchKey", "指定对象不存在"))?;
    let version = file.info["file_version"].as_u64().expect("catalog version");
    let size = file.info["size"].as_u64().expect("catalog size");
    let digest = file.copies.first().map(|copy| copy.digest);
    let modified = file.info["modified"].as_i64();
    let saved = file.info["object_headers"].as_object().map(|object| {
        object
            .iter()
            .filter_map(|(key, val)| Some((key.clone(), val.as_str()?.to_owned())))
            .collect::<BTreeMap<_, _>>()
    });
    let etag = tag(pool, inode(pool, path), version);
    let status = condition_status(headers, &etag, modified)?;
    let range = header_text(headers, "range")?.filter(|_| status == 200);
    let parsed = range
        .map(|range| {
            download::parse_range(range, size)
                .ok_or_else(|| S3Error::new(400, "InvalidArgument", "只支持单个字节 Range"))
        })
        .transpose()?;
    let (start, end) = parsed.and_then(Result::ok).unwrap_or((0, size));
    let mut response = if status == 412 {
        S3Error::new(412, "PreconditionFailed", "对象不满足请求条件").response(head)
    } else if status == 304 {
        let mut response = xml_response(304, "", true);
        response.headers_mut().remove(header::CONTENT_LENGTH);
        response.headers_mut().remove(header::CONTENT_TYPE);
        response
    } else if parsed == Some(Err(())) {
        let mut response = S3Error::new(416, "InvalidRange", "请求范围超出对象长度").response(head);
        response.headers_mut().insert(
            header::CONTENT_RANGE,
            format!("bytes */{size}").parse().unwrap(),
        );
        response
    } else if head {
        let mut response = xml_response(if parsed.is_some() { 206 } else { 200 }, "", true);
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, (end - start).into());
        if parsed.is_some() {
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes {start}-{}/{size}", end - 1).parse().unwrap(),
            );
        }
        response
    } else {
        let permit = Arc::new(permit);
        let result = read_drive_replica(s, &request, file, range, permit.clone()).await?;
        if result.status().as_u16() != if parsed.is_some() { 206 } else { 200 }
            || result
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                != Some(end - start)
        {
            return Err(unavailable("未能读取指定版本的已验证副本"));
        }
        let (parts, body) = result.into_parts();
        Response::from_parts(parts, http::with_permit(body, permit))
    };
    response
        .headers_mut()
        .insert(header::ETAG, etag.parse().expect("ETag"));
    response
        .headers_mut()
        .insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
    if let Some(time) = modified.and_then(|time| chrono::DateTime::from_timestamp(time, 0)) {
        response.headers_mut().insert(
            header::LAST_MODIFIED,
            time.format("%a, %d %b %Y %H:%M:%S GMT")
                .to_string()
                .parse()
                .expect("HTTP date"),
        );
    }
    if matches!(response.status().as_u16(), 200 | 206) {
        response.headers_mut().remove(header::CACHE_CONTROL);
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            "application/octet-stream".parse().unwrap(),
        );
        if let Some(saved) = &saved {
            for (name, value) in saved
                .iter()
                .filter(|(key, _)| !key.starts_with("x-amz-checksum-"))
            {
                response.headers_mut().insert(
                    axum::http::HeaderName::from_bytes(name.as_bytes())
                        .map_err(|_| unavailable("对象元数据名称无效"))?,
                    value.parse().map_err(|_| unavailable("对象元数据值无效"))?,
                );
            }
        }
        if range.is_none()
            && checksum_mode == Some("ENABLED")
            && let Some(digest) = digest
        {
            if let Some(crc32) = saved
                .as_ref()
                .and_then(|headers| checksum::stored_crc32(headers, &digest))
            {
                response
                    .headers_mut()
                    .insert("x-amz-checksum-crc32", crc32.parse().expect("checksum"));
            } else {
                response.headers_mut().insert(
                    "x-amz-checksum-sha256",
                    STANDARD.encode(digest).parse().unwrap(),
                );
            }
        }
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replicated_pool::{CreateReplicatedPool, ReplicatedPoolMember};

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；不访问设备"]
    async fn invalid_replica_direct_fallback_releases_own_claim_and_preserves_replay() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
        let parent = Uuid::new_v4();
        let mut routes = BTreeMap::new();
        let mut members = Vec::new();
        for side in ["A", "B"] {
            let ns = Uuid::new_v4();
            let serial = format!("FANOUT-{side}-{ns}");
            let (route, logical) = catalog.onboard_test_replica_member(&serial, ns).await;
            members.push(ReplicatedPoolMember {
                library_serial: serial.clone(),
                namespace: ns,
                logical_library: Some(logical),
                pool_id: Uuid::new_v4(),
                name: format!("fanout-{side}"),
                tapes: vec![],
                confirm_format: false,
            });
            routes.insert(serial, route);
        }
        catalog
            .admit_replicated_pool(
                &CreateReplicatedPool {
                    version: 1,
                    id: parent,
                    name: format!("fanout-{parent}"),
                    created_at_millis: 1,
                    members,
                },
                &routes,
            )
            .await
            .unwrap();
        catalog.publish_test_replicated_pool(parent).await;
        let spool = std::env::temp_dir().join(format!("tape-replica-fanout-{parent}"));
        let s = FdbS3 {
            catalog: catalog.clone(),
            registry: http::DynamicLibraryRegistry::new_empty(),
            routes: Arc::new(routes),
            dynamic_routes: false,
            gateway: Arc::new(RuntimeContext {
                status: Default::default(),
                files: crate::daemon::file_service::FileService::new(spool.clone()).unwrap(),
                exec: std::sync::Mutex::new(std::sync::mpsc::channel().0),
                node: std::sync::Mutex::new(std::sync::mpsc::channel().0),
                client_addrs: Default::default(),
                wait_timeout: std::time::Duration::from_secs(5),
            }),
            peers: Default::default(),
            writable: true,
            drive_writes: true,
            requests: Arc::new(RequestLimit::default()),
            parent_writes: Default::default(),
            storage: Default::default(),
            member_requests: Arc::new(Semaphore::new(2)),
            loaded_drives: Default::default(),
            recalls: Default::default(),
        };
        let data = vec![0x5a; crate::tape::commands::BATCH_RECORD_BYTES];
        let digest = Sha256::digest(&data)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let send = async |valid: bool, original: Option<Uuid>| {
            let mut payload = data.clone();
            if !valid {
                payload[0] ^= 1;
            }
            let mut request = Request::builder()
                .method("PUT")
                .header(header::CONTENT_LENGTH, payload.len())
                .header("x-amz-content-sha256", &digest);
            if let Some(original) = original {
                request = request.header(OPERATION, original.to_string());
            }
            dispatch(
                &s,
                parent,
                "fanout",
                "body",
                &BTreeMap::new(),
                request.body(Body::from(payload)).unwrap(),
                s.requests.acquire().unwrap(),
            )
            .await
            .unwrap()
        };
        let response = send(false, None).await;
        assert_eq!(response.status(), 400);
        let rejected: Uuid = response.headers()[OPERATION]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let job = catalog
            .replica_archive_status(parent, rejected, false, &s.routes)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job["status"], "cancelled");
        assert!(
            job["members"]
                .as_array()
                .unwrap()
                .iter()
                .all(|member| member["commit"].is_null())
        );
        let original = Uuid::new_v4();
        assert_eq!(send(true, Some(original)).await.status(), 503);
        assert_eq!(send(false, Some(original)).await.status(), 400);
        let job = catalog
            .replica_archive_status(parent, original, false, &s.routes)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job["status"], "waiting");
        assert_eq!(
            catalog
                .replica_archive_status(parent, original, true, &s.routes)
                .await
                .unwrap()
                .unwrap()["status"],
            "cancelled"
        );
        std::fs::remove_dir_all(spool).unwrap();
    }
}
