//! Prepare a stable upload from one catalog read version, without admitting
//! work or changing either media or catalog. The executor selects the tape.
use super::*;
use control::logical_libraries;
use sha2::{Digest, Sha256};

#[derive(Clone, Debug)]
pub struct ActiveUploadSpec {
    pub pool_id: Uuid,
    pub path: Vec<u8>,
    pub operation_id: Uuid,
    pub expected_version: Option<u64>,
    pub size: u64,
    pub digest: ContentDigest,
}

impl ManagedCatalog {
    /// Advisory queue eligibility for a fully received real short record.
    /// Reprove the current root and absence of a private S3 parent plan on
    /// every original/retry. The later reserve still authenticates the intent.
    pub(crate) async fn independent_short_root_upload(
        &self,
        route: ActiveLibraryRoute,
        request: &ActiveFileRequest,
    ) -> Result<bool> {
        use crate::tape::commands::BATCH_RECORD_BYTES;
        if request.expected_version.is_some()
            || request.parent_path != b"/"
            || request.expected_size == 0
            || request.expected_size >= BATCH_RECORD_BYTES as u64
            || !matches!(request.expected_digest, ContentDigest::Sha256(_))
        {
            return Ok(false);
        }
        request.validate()?;
        let pool = request.pool_id.ok_or(CatalogError::Incomplete)?;
        let tr = self.db.create_trx()?;
        let namespace =
            routing::require_expected_active_namespace(&tr, &request.library_serial, Some(route))
                .await?;
        if namespace != request.namespace {
            return Err(CatalogError::OwnerFenced);
        }
        let root = pool_catalog_path(pool, b"/")?;
        let parent = lookup::resolve_active_path_at_mode(
            &tr,
            namespace,
            lookup::path_components(&root)?,
            false,
        )
        .await?;
        if !matches!(parent, Some(ResolvedPath::Directory { id, .. }) if id == request.parent) {
            return Ok(false);
        }
        Ok(
            s3_upload::parents::get_at(&tr, namespace, request.operation_id)
                .await?
                .is_none(),
        )
    }

    /// Preflight only: admission must check this gate again in its transaction.
    pub async fn check_active_pool_gate(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        pool: Uuid,
    ) -> Result<()> {
        control::validate_physical_serial(serial)?;
        let tr = self.db.create_trx()?;
        let namespace = routing::require_runtime_active_owner(&tr, serial, route, owner).await?;
        control::require_pool_library(&tr, namespace, pool, serial).await?;
        logical_libraries::require_pool_inventory_ready_at(&tr, namespace, serial, pool).await?;
        control::require_pool_writable_at(&tr, namespace, pool).await
    }

    pub(crate) async fn check_active_upload_spec_gate(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        spec: &ActiveUploadSpec,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_runtime_active_owner(&tr, serial, route, owner).await?;
        logical_libraries::require_business_pool_at(&tr, ns, serial, spec.pool_id).await?;
        logical_libraries::require_pool_inventory_ready_at(&tr, ns, serial, spec.pool_id).await?;
        require_upload_pool_at(&tr, ns, owner, spec).await
    }

    pub(crate) async fn prepare_drive_upload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        barcode: Option<&str>,
        spec: &ActiveUploadSpec,
    ) -> Result<ActiveFileRequest> {
        control::validate_physical_serial(serial)?;
        let (path, catalog_path) = upload_path(spec)?;
        let tr = self.db.create_trx()?;
        let namespace =
            routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        control::management::handoff::drive::require_admitting(&tr, namespace, serial).await?;
        logical_libraries::require_business_pool_at(&tr, namespace, serial, spec.pool_id).await?;
        logical_libraries::require_pool_inventory_ready_at(&tr, namespace, serial, spec.pool_id)
            .await?;
        control::fs_node_tasks::require_pool_writable_in(&tr, namespace, spec.pool_id, true)
            .await?;
        if let Some(barcode) = barcode {
            let assignment = Self::verified_assignment(&tr, serial, barcode)
                .await?
                .filter(|assignment| {
                    assignment.namespace == namespace && assignment.pool_id == spec.pool_id
                })
                .ok_or(CatalogError::Invalid("磁带不属于目标活动池"))?;
            if !assignment.allows_io() {
                return Err(CatalogError::MediaUnavailable);
            }
        }
        logical_upload_at(
            &tr,
            namespace,
            serial,
            path,
            &catalog_path,
            barcode,
            spec,
            false,
        )
        .await
    }

    pub async fn prepare_active_upload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner_epoch: u64,
        barcode: &str,
        spec: &ActiveUploadSpec,
    ) -> Result<ActiveFileIntent> {
        control::validate_physical_serial(serial)?;
        let tr = self.db.create_trx()?;
        let namespace =
            volume_write_binding::require_for_barcode(&tr, serial, route, owner_epoch, barcode)
                .await?;
        // The intent and every admission gate are read at a single FDB
        // version. Nothing is returned until all gates have passed.
        let (business, pool, inventory, intent) = tokio::join!(
            logical_libraries::require_business_pool_at(&tr, namespace, serial, spec.pool_id),
            require_upload_pool_at(&tr, namespace, owner_epoch, spec),
            logical_libraries::require_pool_inventory_ready_at(
                &tr,
                namespace,
                serial,
                spec.pool_id
            ),
            prepare_upload_at(&tr, namespace, serial, owner_epoch, barcode, spec),
        );
        business?;
        pool?;
        inventory?;
        intent
    }
}

async fn require_upload_pool_at(
    tr: &Transaction,
    ns: Uuid,
    owner: u64,
    spec: &ActiveUploadSpec,
) -> Result<()> {
    let drive_scoped = volume_write_binding::is_drive_epoch(owner);
    if control::replicated_pools::archive::authorize_spec(tr, ns, spec).await? {
        control::fs_node_tasks::require_pool_mutation_barriers_in(
            tr,
            ns,
            spec.pool_id,
            drive_scoped,
        )
        .await?;
        control::reclaim::require_pool_write_at(tr, ns, spec.pool_id).await
    } else {
        control::fs_node_tasks::require_pool_writable_in(tr, ns, spec.pool_id, drive_scoped).await
    }
}

// Callers must prove the write-side gate in this same transaction. Keeping
// construction here prevents maintenance requests from diverging from PUT.
pub(super) async fn prepare_upload_at(
    tr: &Transaction,
    namespace: Uuid,
    serial: &str,
    owner_epoch: u64,
    barcode: &str,
    spec: &ActiveUploadSpec,
) -> Result<ActiveFileIntent> {
    control::validate_physical_serial(serial)?;
    let (path, catalog_path) = upload_path(spec)?;
    let assignment = ManagedCatalog::verified_assignment(tr, serial, barcode)
        .await?
        .filter(|a| a.namespace == namespace && a.pool_id == spec.pool_id)
        .ok_or(CatalogError::Invalid("磁带不属于目标活动池"))?;
    if !assignment.allows_io() {
        return Err(CatalogError::MediaUnavailable);
    }
    tape_monitor::require_data_writable(tr, namespace, serial, barcode).await?;
    let volume = assignment.volume_id.ok_or(CatalogError::Incomplete)?;
    let pool_key = control::pool_key(namespace, spec.pool_id);
    let (execution, observed, pool_raw, file_count, recovering) = tokio::join!(
        volume_write_binding::require_execution_at(tr, namespace, volume, owner_epoch),
        active_volume::observed_at(tr, serial, volume),
        tr.get(&pool_key, false),
        active_volume::file_count_at(tr, serial, volume),
        active_volume::recovery_active(tr, volume),
    );
    execution?;
    let (scan, index) = observed?;
    let pool_raw = pool_raw?.ok_or(CatalogError::Incomplete)?;
    let pool = control::decode_pool(spec.pool_id, &pool_raw)?;
    if file_count? >= pool.file_limit {
        return Err(CatalogError::Incomplete);
    }

    let generation = index
        .generation
        .checked_add(1)
        .ok_or(CatalogError::Invalid("卷代数溢出"))?;
    if recovering? {
        return Err(CatalogError::Incomplete);
    }
    // Drive-scoped preflight can queue a complete request behind the current
    // batch. Its actor fixes the generation when the original intent enters
    // the media kernel and the reservation transaction verifies it again.
    if !volume_write_binding::is_drive_epoch(owner_epoch)
        && (!reservation::volume_reservations_empty(tr, volume, generation).await?
            || !active_batch::unsealed_or_absent_for_recovery(tr, volume, generation).await?)
    {
        return Err(CatalogError::Incomplete);
    }
    let request = logical_upload_at(
        tr,
        namespace,
        serial,
        path,
        &catalog_path,
        Some(barcode),
        spec,
        true,
    )
    .await?;
    Ok(ActiveFileIntent {
        barcode_constraint: request.barcode,
        namespace,
        parent: request.parent,
        parent_path: request.parent_path,
        name: request.name,
        file_id: request.file_id,
        expected_version: request.expected_version,
        operation_id: request.operation_id,
        request_epoch: request.request_epoch,
        library_serial: request.library_serial,
        pool_id: request.pool_id,
        owner_epoch,
        volume_id: volume,
        volume_generation: generation,
        volume_scan_id: scan.id,
        expected_size: request.expected_size,
        expected_digest: request.expected_digest,
    })
}

fn upload_path(spec: &ActiveUploadSpec) -> Result<(&str, Vec<u8>)> {
    if spec.path.len() > 2048
        || spec.pool_id.is_nil()
        || spec.operation_id.is_nil()
        || !matches!(spec.digest, ContentDigest::Sha256(_))
        || spec.expected_version == Some(0)
        || spec.expected_version.unwrap_or(0).checked_add(1).is_none()
    {
        return Err(CatalogError::Invalid("上传准备身份、版本或摘要无效"));
    }
    let path = std::str::from_utf8(&spec.path)
        .map_err(|_| CatalogError::Invalid("上传路径必须是 UTF-8"))?;
    if !crate::ltfs::xml_text_valid(path) {
        return Err(CatalogError::Invalid("LTFS 写入路径包含 XML 1.0 非法字符"));
    }
    if spec.path == b"/" {
        return Err(CatalogError::Invalid("上传路径不能是根目录"));
    }
    let path = path
        .strip_prefix('/')
        .ok_or(CatalogError::Invalid("上传路径必须为绝对路径"))?;
    let catalog_path = pool_catalog_path(spec.pool_id, &spec.path)?;
    Ok((path, catalog_path))
}

async fn logical_upload_at(
    tr: &Transaction,
    namespace: Uuid,
    serial: &str,
    path: &str,
    catalog_path: &[u8],
    barcode: Option<&str>,
    spec: &ActiveUploadSpec,
    physical_rebase: bool,
) -> Result<ActiveFileRequest> {
    let components = lookup::path_components(catalog_path)?;
    let Some((&name, parents)) = components.split_last() else {
        return Err(CatalogError::Invalid("上传路径不能是根目录"));
    };
    let parent_path = path.rsplit_once('/').map_or("", |(parent, _)| parent);
    let parent = if let Some(plan) =
        s3_upload::parents::get_at(tr, namespace, spec.operation_id).await?
    {
        if !plan.matches_spec(spec) || plan.validated_base_version(tr, namespace).await?.is_none() {
            return Err(CatalogError::Invalid("S3 原父目录计划已改变"));
        }
        if tr.get(&plan.claim(namespace)?, false).await?.is_some() {
            return Err(CatalogError::Incomplete);
        }
        plan.parent()?
    } else {
        match lookup::resolve_active_path_at_mode(tr, namespace, parents.to_vec(), false).await? {
            Some(ResolvedPath::Directory { id, .. }) => id,
            _ => return Err(CatalogError::Invalid("上传父目录不存在或不是目录")),
        }
    };
    for claim in [
        reservation::path_key_for(namespace, parent, name),
        active_batch::path_claim_key_for(namespace, parent, name),
    ] {
        if tr.get(&claim, false).await?.is_some() {
            return Err(CatalogError::Incomplete);
        }
    }
    let current = lookup::resolve_active_path_at_mode(tr, namespace, components, false).await?;
    let window = requests::window(tr, namespace).await?;
    let mut fingerprint = Sha256::new();
    fingerprint.update(b"tape-rs/upload-inode/1");
    fingerprint.update(namespace.as_bytes());
    fingerprint.update(spec.operation_id.as_bytes());
    fingerprint.update(window.accepting.to_be_bytes());
    let file_id = match current {
        None if spec.expected_version.is_none() => {
            Uuid::from_bytes(fingerprint.finalize()[..16].try_into().expect("SHA prefix"))
        }
        Some(ResolvedPath::File {
            id,
            head,
            placement,
            copy,
            ..
        }) if spec.expected_version == Some(head.version)
            && placement.pool_id == spec.pool_id
            && !copy
                .media
                .as_ref()
                .is_some_and(|media| media.native_symlink) =>
        {
            id
        }
        _ => {
            return Err(CatalogError::Invalid(
                "路径已存在、版本不匹配、跨池或不是普通文件",
            ));
        }
    };
    let request = ActiveFileRequest {
        barcode: barcode.map(str::to_owned),
        namespace,
        parent,
        parent_path: format!("/{parent_path}").into_bytes(),
        name: name.to_vec(),
        file_id,
        expected_version: spec.expected_version,
        operation_id: spec.operation_id,
        request_epoch: window.accepting,
        library_serial: serial.into(),
        pool_id: Some(spec.pool_id),
        expected_size: spec.size,
        expected_digest: spec.digest,
    };
    // Preparing the same operation after admission must never invent a
    // different target. Clients resume the identity persisted before PUT.
    for kind in *b"0IP" {
        let mut key = requests::epoch_prefix(kind, namespace, window.accepting);
        key.extend_from_slice(spec.operation_id.as_bytes());
        if let Some(raw) = tr.get(&key, false).await? {
            if kind == b'P' && raw.first() == Some(&4) {
                let match_exact =
                    requests::reservation_terminal_result(&raw, &request.fingerprint())?
                        == PublishOutcome::AttemptDiscarded;
                // The actor first chooses a physical barcode and then restores
                // the caller's saved logical barcode constraint (possibly none).
                // Recheck the exact original fingerprint at Q reservation.
                let match_unbound = if !match_exact && physical_rebase && request.barcode.is_some()
                {
                    let mut unbound = request.clone();
                    unbound.barcode = None;
                    requests::reservation_terminal_result(&raw, &unbound.fingerprint())?
                        == PublishOutcome::AttemptDiscarded
                } else {
                    false
                };
                if match_exact || match_unbound {
                    continue;
                }
            }
            return Err(CatalogError::Invalid(
                "请求已使用，请查询并重试保存的原请求",
            ));
        }
    }
    request.ltfs_path()?;
    Ok(request)
}
