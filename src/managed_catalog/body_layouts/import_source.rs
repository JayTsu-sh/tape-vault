//! Actual source extraction for import. Public DTOs are comparison inputs only.
//! The guarded actor capability and original FDB snapshot wrap this private
//! kernel; this module deliberately exposes no constructor from a staged DTO.
use super::*;
use crate::ltfs::index::{FileNode, IndexEntry};
use crate::ltfs::label::LtfsLabel;
use crate::ltfs::recovery::CapturedIndexSource;

/// Extraction alone does not grant publication or device authority. The one
/// decoded body's extent Vec is moved here, never duplicated for staging.
pub(in crate::managed_catalog) struct CapturedImportBody {
    source: IndexSourceIdentity,
    scan: Uuid,
    logical_uid: u64,
    media_version: (u64, u64),
    ee_alias: bool,
    physical_path: String,
    content_digest: ContentDigest,
    layout: BodyLayout<'static>,
}

pub(in crate::managed_catalog) async fn captured_import_body(
    catalog: &ManagedCatalog,
    import: &TapeImport,
    owner: u64,
    captured: &CapturedIndexSource,
    label: &LtfsLabel,
    row: &StagedImportEntry,
    binding: &ImportSourceBinding,
) -> Result<Option<CapturedImportBody>> {
    if !matches!(
        row.source_data.as_deref(),
        Some([StagedSourceData::Data { .. }])
    ) {
        return Ok(None);
    }
    let CapturedImportEntry::Data(body) = capture_body(captured, label, row, 0, binding)? else {
        return Err(CatalogError::Corrupt("导入正文缺少实带布局"));
    };
    if body.content_digest == ContentDigest::Unknown {
        return Err(CatalogError::Invalid("导入正文缺少可信摘要"));
    }
    let storage = LayoutStorage::Import {
        namespace: binding.placement.namespace,
        scan: import.scan(),
    };
    let manifest = body.layout.manifest()?;
    let marker = progress_key(storage, manifest);
    let mut next = 0;
    while next < manifest.chunks {
        let expected = next;
        let layout = &body.layout;
        let identity = &body.source;
        let marker = &marker;
        next = catalog
            .db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        import.require_layout_stage(&tr, owner, identity).await?;
                        let saved = tr.get(marker, false).await?;
                        let first = saved
                            .as_deref()
                            .map(|raw| decode_progress(raw, manifest))
                            .transpose()?
                            .unwrap_or(0);
                        if first > expected {
                            return Ok(first);
                        }
                        if first < expected {
                            return Err(CatalogError::Corrupt("导入正文布局暂存进度倒退"));
                        }
                        let end = (first + CHUNKS_PER_TRANSACTION as u32).min(manifest.chunks);
                        for index in first..end {
                            let bytes = layout.chunk(manifest, index)?;
                            let key = chunk_key(storage, manifest, index);
                            match tr.get(&key, false).await? {
                                Some(old) if old.as_ref() != bytes => {
                                    return Err(CatalogError::Corrupt("导入正文布局分片冲突"));
                                }
                                Some(_) => {}
                                None => tr.set(&key, &bytes),
                            }
                        }
                        tr.set(marker, &progress(manifest, end));
                        Ok(end)
                    }
                    .await,
                )
            })
            .await??;
    }
    catalog.verify_body_layout_object(storage, manifest).await?;
    Ok(Some(body))
}

enum CapturedImportEntry {
    Data(CapturedImportBody),
    MetadataOnly,
}

impl CapturedImportBody {
    pub(in crate::managed_catalog) async fn binding_rows(
        &self,
        tr: &Transaction,
        namespace: Uuid,
        file: Uuid,
        copy_id: Uuid,
        copy: &PhysicalCopy,
        exact_raw: &[u8],
    ) -> Result<[(Vec<u8>, Vec<u8>); 2]> {
        let binding = self.bind_exact_copy(namespace, file, copy_id, copy, exact_raw)?;
        require_complete(tr, binding.storage(), binding.manifest).await?;
        let raw = binding.encode()?;
        let marker = required_copy_value(&raw).to_vec();
        Ok([
            (binding_key(namespace, file, copy_id), raw),
            (required_copy_key(namespace, file, copy_id), marker),
        ])
    }
    // The original projection transaction chooses the inode/copy/version and
    // encodes exact R first. No stage record predicts or reserves those IDs.
    fn bind_exact_copy(
        &self,
        namespace: Uuid,
        file: Uuid,
        copy_id: Uuid,
        copy: &PhysicalCopy,
        exact_raw: &[u8],
    ) -> Result<CopyLayoutBinding> {
        let media = copy
            .media
            .as_ref()
            .ok_or(CatalogError::Corrupt("导入正文缺少原物理投影"))?;
        if !matches!(decode_stored_copy(exact_raw)?, StoredCopy::Present(actual) if &actual == copy)
            || copy.origin != CopyOrigin::Imported
            || copy.volume_id != self.layout.volume
            || copy.volume_generation != self.source.head().generation
            || copy.volume_scan_id != self.scan
            || copy.ltfs_file_uid != self.layout.uid
            || copy.size != self.layout.length
            || copy.content_digest != self.content_digest
            || media.native_symlink
            || media.logical_file_uid != self.logical_uid
            || media.version != self.media_version
            || media.ee_alias != self.ee_alias
            || format!("/{}", media.physical_path) != self.physical_path
        {
            return Err(CatalogError::Corrupt("导入最终 R 与实际正文来源不同"));
        }
        let binding = CopyLayoutBinding {
            #[cfg(test)]
            shared_deferred: false,
            namespace,
            file,
            copy: copy_id,
            version: copy.version,
            scan: copy.volume_scan_id,
            body_uid: copy.ltfs_file_uid,
            length: copy.size,
            content_digest: copy.content_digest,
            source: self.source.head().into(),
            provenance: LayoutProvenance::VerifiedCopySource {
                import_scoped: true,
                copy_record_sha: copy_record_digest(exact_raw),
                source_identity_sha: self.source.fingerprint(),
                source_identity: self.source.clone(),
            },
            path: self.physical_path.clone(),
            manifest: self.layout.manifest()?,
        };
        binding.validate()?;
        if !binding.matches_raw_copy(Some(exact_raw))
            || !binding.matches_copy(namespace, file, copy_id, copy, self.source.head().into())
        {
            return Err(CatalogError::Corrupt("导入最终布局绑定与原 R 不同"));
        }
        Ok(binding)
    }
}

fn source_error(error: impl std::fmt::Display) -> CatalogError {
    CatalogError::Cache(error.to_string())
}

fn file_at_uid(captured: &CapturedIndexSource, uid: u64) -> Result<(String, FileNode)> {
    match captured.entry_by_uid(uid).map_err(source_error)? {
        Some(IndexEntry::File { path, node }) if node.meta.file_uid == uid => Ok((path, node)),
        _ => Err(CatalogError::Corrupt("导入真实来源 fileuid 不是唯一文件")),
    }
}

fn capture_body(
    captured: &CapturedIndexSource,
    label: &LtfsLabel,
    row: &StagedImportEntry,
    source_ordinal: usize,
    binding: &ImportSourceBinding,
) -> Result<CapturedImportEntry> {
    let selected = row
        .path
        .sources
        .get(source_ordinal)
        .ok_or(CatalogError::Incomplete)?;
    let uid = *row
        .source_file_uids
        .get(source_ordinal)
        .ok_or(CatalogError::Incomplete)?;
    let data = row
        .source_data
        .as_ref()
        .and_then(|sources| sources.get(source_ordinal))
        .ok_or(CatalogError::Incomplete)?;
    let identity = captured.identity().map_err(source_error)?;
    if label.volume_uuid != selected.volume_id
        || label.volume_uuid != binding.placement.volume_id
        || index_evidence::expected_index(&identity) != binding.source
        || binding.placement.pool_id != row.path.pool_id
        || binding.placement.barcode != selected.barcode
        || binding.scan.generation != selected.generation
        || selected.candidate.logical_path != row.path.logical_path
        || !staged_import::source_data_matches(&selected.candidate, uid, data, true)
    {
        return Err(CatalogError::Corrupt("导入实际来源与原候选、卷或构造不同"));
    }
    let (logical_path, logical) = file_at_uid(captured, uid)?;
    let attributes = NodeAttributes::from_file(&logical)?;
    let candidate = import_spool::import_candidate(
        &logical_path,
        NodeKind::File,
        Some(logical.length),
        &attributes,
    )
    .map_err(source_error)?;
    if logical_path != selected.candidate.physical_path
        || candidate.as_ref() != Some(&selected.candidate)
        || (source_ordinal == row.path.winner && attributes != row.current_attributes)
    {
        return Err(CatalogError::Corrupt("导入候选与真实逻辑节点不同"));
    }
    let StagedSourceData::Data {
        file_uid,
        length,
        content_digest,
        ee_alias,
        data_path,
    } = data
    else {
        return match data {
            StagedSourceData::NativeSymlink
                if logical.symlink.is_some()
                    && attributes.link_kind()? == super::super::link_kind::LinkKind::Native =>
            {
                Ok(CapturedImportEntry::MetadataOnly)
            }
            _ => Err(CatalogError::Corrupt("导入元数据节点与真实来源类型不同")),
        };
    };
    let (physical_path, body) = if *ee_alias {
        if attributes.link_kind()? != super::super::link_kind::LinkKind::EeAlias {
            return Err(CatalogError::Corrupt("导入 EE 正文没有原别名证明"));
        }
        let target = import_spool::resolve_ee_alias_target(
            &logical_path,
            logical.symlink.as_deref().ok_or(CatalogError::Incomplete)?,
        )
        .map_err(source_error)?;
        if data_path.as_deref() != Some(target.as_str()) {
            return Err(CatalogError::Corrupt("导入 EE 正文路径与原别名不同"));
        }
        // Drop the alias before decoding the body. Only one body extent array
        // survives into the producer; a native symlink is never empty Data.
        drop(logical);
        let (actual_path, actual) = file_at_uid(captured, *file_uid)?;
        if actual_path != target {
            return Err(CatalogError::Corrupt("导入 EE 正文 UID 与路径不同"));
        }
        (actual_path, actual)
    } else {
        if logical.symlink.is_some() || *file_uid != uid || data_path.is_some() {
            return Err(CatalogError::Corrupt("导入普通正文与原逻辑 UID 不同"));
        }
        (logical_path, logical)
    };
    if body.symlink.is_some()
        || body.meta.file_uid != *file_uid
        || body.length != *length
        || ContentDigest::from_ltfs_xattrs(&body.xattrs)? != *content_digest
    {
        return Err(CatalogError::Corrupt("导入真实正文 UID、长度或摘要不同"));
    }
    let layout = BodyLayout::new(
        label.volume_uuid,
        body.meta.file_uid,
        body.length,
        label.blocksize,
        [label.index_partition, label.data_partition],
        body.extents,
    )?;
    Ok(CapturedImportEntry::Data(CapturedImportBody {
        source: identity,
        scan: binding.scan.id,
        logical_uid: uid,
        media_version: selected.candidate.version,
        ee_alias: *ee_alias,
        physical_path: format!("/{physical_path}"),
        content_digest: *content_digest,
        layout,
    }))
}
