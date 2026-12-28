//! Original S3 replacement attributes, bound before any physical append.
use super::*;
use crate::ltfs::index::{NodeMeta, Xattr};
use crate::ltfs::volume::FileMetadata;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(super) mod parents;

const LIMIT: usize = 32_000;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    version: u8,
    request: [u8; 32],
    meta: NodeMeta,
    xattrs: Vec<Xattr>,
    checksum: [u8; 32],
}
fn key(request: &ActiveFileRequest) -> Vec<u8> {
    let mut key = control::management::prefix(request.namespace, b'Q');
    key.push(b'U');
    key.extend_from_slice(&request.request_epoch.to_be_bytes());
    key.extend_from_slice(request.operation_id.as_bytes());
    key
}
fn encode(request: &ActiveFileRequest, metadata: &FileMetadata) -> Result<Vec<u8>> {
    request.validate()?;
    let fields = serde_json::to_vec(&(request.fingerprint(), &metadata.meta, &metadata.xattrs))
        .map_err(|_| CatalogError::Invalid("S3 上传属性编码失败"))?;
    let mut digest = Sha256::new();
    digest.update(b"tape-rs/s3-upload-attributes/1");
    digest.update(&fields);
    let bytes = serde_json::to_vec(&Wire {
        version: 1,
        request: request.fingerprint(),
        meta: metadata.meta.clone(),
        xattrs: metadata.xattrs.clone(),
        checksum: digest.finalize().into(),
    })
    .map_err(|_| CatalogError::Invalid("S3 上传属性编码失败"))?;
    if bytes.len() > LIMIT {
        return Err(CatalogError::Invalid("S3 上传属性超过预算"));
    }
    Ok(bytes)
}
fn decode(bytes: &[u8], request: &ActiveFileRequest) -> Result<FileMetadata> {
    if bytes.len() > LIMIT {
        return Err(CatalogError::Corrupt("S3 上传属性超过预算"));
    }
    let wire: Wire =
        serde_json::from_slice(bytes).map_err(|_| CatalogError::Corrupt("S3 上传属性记录损坏"))?;
    let metadata = FileMetadata {
        meta: wire.meta,
        xattrs: wire.xattrs,
    };
    if wire.version != 1
        || wire.request != request.fingerprint()
        || encode(request, &metadata)? != bytes
    {
        return Err(CatalogError::Corrupt("S3 上传属性与原请求或摘要不一致"));
    }
    Ok(metadata)
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OriginalOperation {
    version: u8,
    fingerprint: [u8; 32],
    request: ActiveFileRequest,
}

fn operation_key(namespace: Uuid, operation: Uuid) -> Vec<u8> {
    let mut key = control::management::prefix(namespace, b'Q');
    key.push(b'O');
    key.extend_from_slice(operation.as_bytes());
    key
}

/// Exact bounded source rows for a shared original member.
pub(in crate::managed_catalog) async fn shared_metadata_page_at(
    tr: &Transaction,
    request: &ActiveFileRequest,
) -> Result<Vec<u8>> {
    let attributes = tr.get(&key(request), false).await?;
    let operation = tr
        .get(
            &operation_key(request.namespace, request.operation_id),
            false,
        )
        .await?;
    let a = attributes.as_deref().unwrap_or_default();
    let o = operation.as_deref().unwrap_or_default();
    if attributes.as_ref().is_some_and(|row| row.is_empty())
        || operation.as_ref().is_some_and(|row| row.is_empty())
        || a.len() > LIMIT
        || o.len() > LIMIT
    {
        return Err(CatalogError::Corrupt("共享原 S3 属性记录无效"));
    }
    let mut page = Vec::with_capacity(8 + a.len() + o.len());
    page.extend_from_slice(&(a.len() as u32).to_be_bytes());
    page.extend_from_slice(&(o.len() as u32).to_be_bytes());
    page.extend_from_slice(a);
    page.extend_from_slice(o);
    decode_shared_metadata_page(&page, request)?;
    Ok(page)
}

pub(in crate::managed_catalog) fn decode_shared_metadata_page(
    page: &[u8],
    request: &ActiveFileRequest,
) -> Result<Option<FileMetadata>> {
    let corrupt = || CatalogError::Corrupt("共享原 S3 属性或原操作不同");
    if page.len() < 8 {
        return Err(corrupt());
    }
    let a = u32::from_be_bytes(page[..4].try_into().unwrap()) as usize;
    let o = u32::from_be_bytes(page[4..8].try_into().unwrap()) as usize;
    if a > LIMIT || o > LIMIT || page.len() != 8 + a + o || (a == 0 && o != 0) {
        return Err(corrupt());
    }
    if o != 0 {
        let original = decode_operation(&page[8 + a..], request.namespace, request.operation_id)?;
        if original.request != *request {
            return Err(corrupt());
        }
    }
    if a == 0 {
        Ok(None)
    } else {
        decode(&page[8..8 + a], request)
            .map(Some)
            .map_err(|_| corrupt())
    }
}

fn encode_operation(original: &OriginalOperation) -> Result<Vec<u8>> {
    let payload =
        serde_json::to_vec(original).map_err(|_| CatalogError::Invalid("S3 原操作身份编码失败"))?;
    if payload.len() + 32 > LIMIT {
        return Err(CatalogError::Invalid("S3 原操作身份超过预算"));
    }
    let mut raw = Sha256::new()
        .chain_update(b"tape-rs/s3-original-operation/1")
        .chain_update(operation_key(
            original.request.namespace,
            original.request.operation_id,
        ))
        .chain_update(&payload)
        .finalize()
        .to_vec();
    raw.extend_from_slice(&payload);
    Ok(raw)
}

fn decode_operation(raw: &[u8], namespace: Uuid, operation: Uuid) -> Result<OriginalOperation> {
    let corrupt = || CatalogError::Corrupt("S3 原操作身份记录损坏");
    if !(33..=LIMIT).contains(&raw.len()) {
        return Err(corrupt());
    }
    let original: OriginalOperation = serde_json::from_slice(&raw[32..]).map_err(|_| corrupt())?;
    original.request.validate().map_err(|_| corrupt())?;
    if original.version != 1
        || original.request.namespace != namespace
        || original.request.operation_id != operation
        || encode_operation(&original).map_err(|_| corrupt())? != raw
    {
        return Err(corrupt());
    }
    Ok(original)
}

/// Canonical upload attributes captured at one read version before a selected
/// paged group opens its direct data sources.
pub(crate) struct PagedUploadMetadata {
    pub attributes: Option<FileMetadata>,
    pub digest: [u8; 32],
}

impl ManagedCatalog {
    pub(crate) async fn s3_original_upload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        operation: Uuid,
        fingerprint: [u8; 32],
    ) -> Result<Option<ActiveFileRequest>> {
        let tr = self.db.create_trx()?;
        let namespace =
            routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        let Some(raw) = tr.get(&operation_key(namespace, operation), false).await? else {
            return Ok(None);
        };
        let original = decode_operation(&raw, namespace, operation)?;
        if original.fingerprint != fingerprint || original.request.library_serial != serial {
            return Err(CatalogError::IdempotencyMismatch);
        }
        let metadata = tr
            .get(&key(&original.request), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        decode(&metadata, &original.request)?;
        Ok(Some(original.request))
    }

    pub(crate) async fn remember_s3_upload_operation(
        &self,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ActiveFileRequest,
        metadata: &FileMetadata,
        fingerprint: [u8; 32],
    ) -> Result<()> {
        self.remember_s3_upload(route, owner, request, metadata, Some(fingerprint))
            .await
    }

    pub(crate) async fn remember_s3_upload_metadata(
        &self,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ActiveFileRequest,
        metadata: &FileMetadata,
    ) -> Result<()> {
        self.remember_s3_upload(route, owner, request, metadata, None)
            .await
    }

    async fn remember_s3_upload(
        &self,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ActiveFileRequest,
        metadata: &FileMetadata,
        fingerprint: Option<[u8; 32]>,
    ) -> Result<()> {
        let bytes = encode(request, metadata)?;
        self.db
            .run(|tr, _| {
                let bytes = &bytes;
                async move {
                    requests::retry_result(
                        async {
                            if volume_write_binding::require_for_request(&tr, route, owner, request)
                                .await?
                                != request.namespace
                            {
                                return Err(CatalogError::Incomplete);
                            }
                            let key = key(request);
                            let new_operation = if let Some(fingerprint) = fingerprint {
                                let op_key = operation_key(request.namespace, request.operation_id);
                                if let Some(saved) = tr.get(&op_key, false).await? {
                                    let original = decode_operation(
                                        &saved,
                                        request.namespace,
                                        request.operation_id,
                                    )?;
                                    if original.fingerprint != fingerprint
                                        || original.request != *request
                                    {
                                        return Err(CatalogError::IdempotencyMismatch);
                                    }
                                    // The first operation also fixed its timestamps and
                                    // metadata. A concurrent retry cannot replace them.
                                    let old = tr
                                        .get(&key, false)
                                        .await?
                                        .ok_or(CatalogError::Incomplete)?;
                                    decode(&old, request)?;
                                    return Ok(());
                                }
                                let original = encode_operation(&OriginalOperation {
                                    version: 1,
                                    fingerprint,
                                    request: request.clone(),
                                })?;
                                Some((op_key, original))
                            } else {
                                None
                            };
                            if let Some(saved) = tr.get(&key, false).await? {
                                decode(&saved, request)?;
                                if saved.as_ref() != bytes.as_slice() {
                                    return Err(CatalogError::IdempotencyMismatch);
                                }
                            } else {
                                tr.set(&key, bytes);
                            }
                            if let Some((op_key, original)) = new_operation {
                                tr.set(&op_key, &original);
                            }
                            Ok(())
                        }
                        .await,
                    )
                }
            })
            .await?
    }
    pub(crate) async fn capture_paged_upload_metadata(
        &self,
        route: ActiveLibraryRoute,
        requests: &[ActiveFileRequest],
    ) -> Result<Vec<PagedUploadMetadata>> {
        let first = requests.first().ok_or(CatalogError::Incomplete)?;
        let tr = self.db.create_trx()?;
        if routing::require_expected_active_namespace(&tr, &first.library_serial, Some(route))
            .await?
            != first.namespace
            || requests.iter().any(|request| {
                request.namespace != first.namespace
                    || request.library_serial != first.library_serial
                    || request.expected_version.is_some()
            })
        {
            return Err(CatalogError::Invalid("分页原上传属性请求范围不同"));
        }
        futures_util::future::try_join_all(requests.iter().map(|request| async {
            let page = shared_metadata_page_at(&tr, request).await?;
            Ok(PagedUploadMetadata {
                attributes: decode_shared_metadata_page(&page, request)?,
                digest: Sha256::digest(&page).into(),
            })
        }))
        .await
    }

    pub(crate) async fn s3_upload_metadata(
        &self,
        route: ActiveLibraryRoute,
        request: &ActiveFileRequest,
    ) -> Result<Option<FileMetadata>> {
        let tr = self.db.create_trx()?;
        if routing::require_expected_active_namespace(&tr, &request.library_serial, Some(route))
            .await?
            != request.namespace
        {
            return Err(CatalogError::Incomplete);
        }
        tr.get(&key(request), false)
            .await?
            .map(|bytes| decode(&bytes, request))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn original_s3_attributes_reject_corruption_and_another_upload_identity() {
        let request = ActiveFileRequest {
            namespace: Uuid::new_v4(),
            parent: Uuid::new_v4(),
            parent_path: b"/".to_vec(),
            name: b"object".to_vec(),
            file_id: Uuid::new_v4(),
            expected_version: None,
            operation_id: Uuid::new_v4(),
            request_epoch: 1,
            library_serial: "SIM".into(),
            pool_id: Some(Uuid::new_v4()),
            barcode: None,
            expected_size: 3,
            expected_digest: ContentDigest::Sha256(Sha256::digest(b"abc").into()),
        };
        let metadata = FileMetadata::replacement(vec![Xattr {
            key: "tapers.s3.headers".into(),
            value: "e30=".into(),
            base64: true,
        }]);
        let bytes = encode(&request, &metadata).unwrap();
        assert_eq!(decode(&bytes, &request).unwrap().xattrs, metadata.xattrs);
        let other = ActiveFileRequest {
            operation_id: Uuid::new_v4(),
            ..request.clone()
        };
        assert!(decode(&bytes, &other).is_err());
        assert_ne!(key(&request), key(&other));
        let mut corrupt: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        corrupt["xattrs"][0]["value"] = serde_json::json!("changed");
        assert!(decode(&serde_json::to_vec(&corrupt).unwrap(), &request).is_err());
        assert!(decode(&bytes[..bytes.len() - 1], &request).is_err());
        let huge = FileMetadata::replacement(vec![Xattr {
            key: "large".into(),
            value: "x".repeat(LIMIT),
            base64: false,
        }]);
        assert!(encode(&request, &huge).is_err());
    }
}
