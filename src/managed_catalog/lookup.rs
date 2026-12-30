//! Read a logical path, current copy and physical placement at one FDB version.

use super::*;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;

use crate::catalog::volume_extents::{CachedFile, ExpectedIndex, VolumeExtentCache};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedPath {
    Directory {
        id: Uuid,
        version: u64,
        attributes: Option<NodeAttributes>,
    },
    File {
        id: Uuid,
        head: FileHead,
        copy: Box<PhysicalCopy>,
        placement: VolumePlacement,
        attributes: Option<NodeAttributes>,
        object_metadata: Option<ObjectMetadata>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedRead {
    pub id: Uuid,
    pub head: FileHead,
    pub copy: PhysicalCopy,
    pub placement: VolumePlacement,
    pub physical: CachedFile,
    pub attributes: Option<NodeAttributes>,
}

/// Managed metadata from the catalog snapshot; physical extents live in a
/// separately verified, bounded read plan rather than a local business mirror.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadMetadata {
    pub id: Uuid,
    pub head: FileHead,
    pub copy: PhysicalCopy,
    pub placement: VolumePlacement,
    pub attributes: Option<NodeAttributes>,
}

impl From<&ResolvedRead> for ReadMetadata {
    fn from(read: &ResolvedRead) -> Self {
        Self {
            id: read.id,
            head: read.head.clone(),
            copy: read.copy.clone(),
            placement: read.placement.clone(),
            attributes: read.attributes.clone(),
        }
    }
}

pub(super) enum PhysicalReadView<'a> {
    Cached(&'a CachedFile),
    Sealed(&'a VerifiedPhysicalPlan),
}
impl PhysicalReadView<'_> {
    pub(super) fn path(&self) -> &str {
        match self {
            Self::Cached(file) => &file.path,
            Self::Sealed(plan) => plan.path(),
        }
    }
    pub(super) fn length(&self) -> u64 {
        match self {
            Self::Cached(file) => file.length,
            Self::Sealed(plan) => plan.length(),
        }
    }
    pub(super) fn symlink(&self) -> bool {
        matches!(self, Self::Cached(file) if file.symlink.is_some())
    }
    pub(super) fn matches_extents(&self, expected: &[crate::ltfs::index::Extent]) -> Result<bool> {
        match self {
            Self::Cached(file) => Ok(file.extents == expected),
            Self::Sealed(plan) => plan
                .matches_extents(expected)
                .map_err(|error| CatalogError::Cache(error.to_string())),
        }
    }
}

/// A file plan and the exact index construct that supplies its extents.
/// The caller must still verify the medium and owner/PR before tape I/O.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedActiveRead {
    pub read: ResolvedRead,
    pub source: ActiveIndexIdentity,
    pub baseline: Option<crate::ltfs::recovery::IndexSourceIdentity>,
}

/// A cache-independent file lookup. The path and published metadata remain
/// bound to the exact FDB version that supplied the source index identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveReadSource {
    resolved: ResolvedPath,
    path: Vec<u8>,
    layout: Option<CopyLayoutBinding>,
    marker_upgrade: bool,
    snapshot: Option<std::sync::Arc<body_layouts::CopyReadSnapshot>>,
    location: body_layouts::BindingLocation,
    ledger: Option<RetainedLedgerAuthority>,
    pub source: ActiveIndexIdentity,
    pub baseline: Option<crate::ltfs::recovery::IndexSourceIdentity>,
}

impl ActiveReadSource {
    pub(crate) fn copy(&self) -> &PhysicalCopy {
        match &self.resolved {
            ResolvedPath::File { copy, .. } => copy,
            ResolvedPath::Directory { .. } => unreachable!("source lookup accepts files only"),
        }
    }

    pub fn placement(&self) -> &VolumePlacement {
        match &self.resolved {
            ResolvedPath::File { placement, .. } => placement,
            ResolvedPath::Directory { .. } => unreachable!("source lookup accepts files only"),
        }
    }

    pub(crate) fn metadata(&self) -> ReadMetadata {
        let ResolvedPath::File {
            id,
            head,
            copy,
            placement,
            attributes,
            ..
        } = &self.resolved
        else {
            unreachable!("source lookup accepts files only")
        };
        ReadMetadata {
            id: *id,
            head: head.clone(),
            copy: (**copy).clone(),
            placement: placement.clone(),
            attributes: attributes.clone(),
        }
    }

    pub(crate) fn layout_binding(&self) -> Option<&CopyLayoutBinding> {
        self.layout.as_ref()
    }

    pub(in crate::managed_catalog) fn binding_location(&self) -> &body_layouts::BindingLocation {
        &self.location
    }

    pub(crate) fn needs_marker_upgrade(&self) -> bool {
        self.marker_upgrade
    }

    pub(in crate::managed_catalog) fn existing_snapshot(
        &self,
    ) -> Option<&std::sync::Arc<body_layouts::CopyReadSnapshot>> {
        self.snapshot.as_ref()
    }

    pub(crate) fn has_existing_snapshot(&self) -> bool {
        self.snapshot.is_some()
    }

    pub(in crate::managed_catalog) fn retained_authority(
        &self,
    ) -> Option<&RetainedLedgerAuthority> {
        self.ledger.as_ref()
    }
    pub(crate) fn is_retained(&self) -> bool {
        self.ledger.is_some()
    }
    pub(crate) async fn take_queued_body_plan(
        &self,
        catalog: &ManagedCatalog,
        plans: &mut Vec<VerifiedPhysicalPlan>,
    ) -> crate::error::Result<Option<VerifiedPhysicalPlan>> {
        let Some(binding) = self
            .layout_binding()
            .filter(|_| matches!(self.location, body_layouts::BindingLocation::Ordinary))
        else {
            return Ok(None);
        };
        let Some(index) = plans.iter().position(|plan| plan.matches_binding(binding)) else {
            return Ok(None);
        };
        // The extent is immutable. Its completeness and selection are not.
        catalog
            .require_read_plan_binding(binding, &self.location)
            .await
            .map_err(|error| crate::error::TapeError::Catalog(error.to_string()))?;
        Ok(Some(plans.swap_remove(index)))
    }

    pub(crate) async fn prepare_inline_body_plan(
        &self,
        catalog: &ManagedCatalog,
        maximum_bytes: u64,
    ) -> crate::error::Result<Option<VerifiedPhysicalPlan>> {
        let binding = self
            .layout
            .as_ref()
            .ok_or_else(|| crate::error::TapeError::Catalog("缺少 FDB 正文布局绑定".into()))?;
        catalog
            .prepare_inline_body_read_plan_at(binding, &self.location, maximum_bytes)
            .await
    }

    pub(crate) async fn prepare_body_plan(
        &self,
        catalog: &ManagedCatalog,
        file: std::fs::File,
        maximum_bytes: u64,
    ) -> crate::error::Result<VerifiedPhysicalPlan> {
        let binding = self
            .layout
            .as_ref()
            .ok_or_else(|| crate::error::TapeError::Catalog("缺少 FDB 正文布局绑定".into()))?;
        catalog
            .prepare_body_read_plan_at(binding, &self.location, file, maximum_bytes)
            .await
    }

    pub(crate) fn same_selection(&self, other: &Self) -> bool {
        self.resolved == other.resolved && self.path == other.path && self.source == other.source
    }

    /// Resolve the original body from a freshly verified recorded source.
    /// This never accepts an extent cache as proof of the on-tape contents.
    pub(crate) fn captured_body(
        &self,
        captured: &crate::ltfs::recovery::CapturedIndexSource,
    ) -> Result<(String, crate::ltfs::index::FileNode)> {
        if matches!(self.copy().origin, CopyOrigin::DeferredBody { .. }) {
            return Err(CatalogError::Incomplete);
        }
        if ActiveIndexIdentity::from(captured.construct()) != self.source
            || self.baseline.as_ref().is_some_and(|identity| {
                captured
                    .identity()
                    .as_ref()
                    .map_or(true, |actual| actual != identity)
            })
        {
            return Err(CatalogError::Corrupt("实读正文来源不是原已记录索引"));
        }
        let copy = self.copy();
        let crate::ltfs::index::IndexEntry::File { path, node } = captured
            .entry_by_uid(copy.ltfs_file_uid)
            .map_err(|error| CatalogError::Cache(error.to_string()))?
            .ok_or(CatalogError::Incomplete)?
        else {
            return Err(CatalogError::Corrupt("正文 UID 不是普通文件"));
        };
        if node.symlink.is_some() || node.length != copy.size {
            return Err(CatalogError::Corrupt("正文 UID 类型或长度与副本不同"));
        }
        if let Some(media) = &copy.media {
            if media.native_symlink || path != media.physical_path {
                return Err(CatalogError::Corrupt("实读正文与原生副本数据路径不同"));
            }
            let crate::ltfs::index::IndexEntry::File {
                path: logical_path,
                node: logical,
            } = captured
                .entry_by_uid(media.logical_file_uid)
                .map_err(|error| CatalogError::Cache(error.to_string()))?
                .ok_or(CatalogError::Incomplete)?
            else {
                return Err(CatalogError::Corrupt("原生逻辑 UID 不是文件"));
            };
            if media.ee_alias != logical.symlink.is_some()
                || self
                    .metadata()
                    .attributes
                    .as_ref()
                    .and_then(NodeAttributes::meta)
                    .is_some_and(|meta| meta.file_uid != media.logical_file_uid)
            {
                return Err(CatalogError::Corrupt("原生逻辑来源类型或 UID 不同"));
            }
            if let Some(target) = &logical.symlink {
                if import_spool::resolve_ee_alias_target(&logical_path, target)
                    .map_err(|error| CatalogError::Cache(error.to_string()))?
                    != path
                {
                    return Err(CatalogError::Corrupt("EE 别名不指向原始正文"));
                }
            } else if logical_path != path || media.logical_file_uid != copy.ltfs_file_uid {
                return Err(CatalogError::Corrupt("原生普通文件与正文身份不同"));
            }
        } else {
            let logical = std::str::from_utf8(&self.path)
                .map_err(|_| CatalogError::Invalid("LTFS 路径必须为 UTF-8"))?;
            let prefix = format!("/{}/", self.placement().pool_id);
            if logical.strip_prefix(&prefix).is_none() {
                return Err(CatalogError::Corrupt("活动副本缺少池内路径"));
            }
        }
        Ok((path, node))
    }

    /// The projection is selected at the same FDB read version as the copy.
    /// Loading checks immutable chunks and rechecks the exact binding afterward.
    pub(crate) async fn body_layout(
        &self,
        catalog: &ManagedCatalog,
        maximum_bytes: u64,
    ) -> Result<Option<BodyLayout<'static>>> {
        if let (body_layouts::BindingLocation::Paged(reference), Some(binding)) =
            (&self.location, &self.layout)
        {
            let tr = catalog.db.create_trx()?;
            let member =
                reservation::directory_overlay::typed::require_binding_at(&tr, *reference, binding)
                    .await?;
            return Ok(binding
                .fits_read_budget(maximum_bytes)
                .then_some(member.layout));
        }
        match &self.layout {
            Some(binding) => catalog.load_body_layout(binding, maximum_bytes).await,
            None => Ok(None),
        }
    }

    pub(crate) fn plan_from_layout(&self, layout: &BodyLayout<'_>) -> Result<ResolvedActiveRead> {
        let ResolvedPath::File {
            id,
            head,
            copy,
            placement,
            attributes,
            ..
        } = self.resolved.clone()
        else {
            return Err(CatalogError::Invalid("目录不能作为正文布局读取"));
        };
        let binding = self.layout.as_ref().ok_or(CatalogError::Incomplete)?;
        if !binding.matches_copy(placement.namespace, id, head.copy_id, &copy, self.source)
            || layout.volume() != copy.volume_id
            || layout.uid() != copy.ltfs_file_uid
            || layout.length() != copy.size
            || layout.manifest()?.digest() != binding.layout_digest()
        {
            return Err(CatalogError::Corrupt("正文布局与当前读取副本不一致"));
        }
        Ok(ResolvedActiveRead {
            read: ResolvedRead {
                id,
                head,
                copy: *copy,
                placement,
                attributes,
                physical: CachedFile {
                    path: binding
                        .path()
                        .strip_prefix('/')
                        .ok_or(CatalogError::Corrupt("正文布局物理路径缺少卷根"))?
                        .to_owned(),
                    length: layout.length(),
                    symlink: None,
                    extents: layout.extents().to_vec(),
                },
            },
            source: self.source,
            baseline: self.baseline.clone(),
        })
    }

    pub fn plan_read(self, cache_path: &Path) -> Result<ResolvedActiveRead> {
        if matches!(self.copy().origin, CopyOrigin::DeferredBody { .. }) {
            return Err(CatalogError::Incomplete);
        }
        let expected = ExpectedIndex {
            volume_uuid: self.source.volume_uuid,
            generation: self.source.generation,
            location: self.source.location,
            sha256: self.source.sha256,
        };
        let cache = if let Some(identity) = &self.baseline {
            VolumeExtentCache::open_captured(cache_path, identity)
        } else if self.source.incremental {
            VolumeExtentCache::open_incremental(cache_path, expected)
        } else {
            VolumeExtentCache::open(cache_path, expected)
        }
        .map_err(|error| CatalogError::Cache(error.to_string()))?;
        Ok(ResolvedActiveRead {
            read: plan_read(self.resolved, &self.path, &cache)?,
            source: self.source,
            baseline: self.baseline,
        })
    }
}

pub(super) fn path_components(path: &[u8]) -> Result<Vec<&[u8]>> {
    if path.first() != Some(&b'/') {
        return Err(CatalogError::Invalid("目录路径必须以 / 开头"));
    }
    if path == b"/" {
        return Ok(Vec::new());
    }
    let components: Vec<_> = path[1..].split(|byte| *byte == b'/').collect();
    if components.len() > usize::from(MAX_DEPTH) {
        return Err(CatalogError::Invalid("目录路径层数超过上限"));
    }
    for component in &components {
        validate_name(component)?;
    }
    Ok(components)
}

fn path_pool(components: &[&[u8]]) -> Result<Uuid> {
    let pool = components
        .first()
        .and_then(|name| std::str::from_utf8(name).ok())
        .and_then(|name| Uuid::parse_str(name).ok())
        .filter(|pool| !pool.is_nil())
        .ok_or(CatalogError::Invalid("活动目录路径必须以池 UUID 开始"))?;
    if pool.to_string().as_bytes() != components[0] {
        return Err(CatalogError::Invalid("池 UUID 路径格式不规范"));
    }
    Ok(pool)
}

async fn require_pool_path_at(
    tr: &Transaction,
    namespace: Uuid,
    serial: &str,
    components: &[&[u8]],
) -> Result<Uuid> {
    let pool = path_pool(components)?;
    require_readable_pool_at(tr, namespace, serial, pool).await?;
    Ok(pool)
}

async fn require_readable_pool_at(
    tr: &Transaction,
    namespace: Uuid,
    serial: &str,
    pool: Uuid,
) -> Result<()> {
    let (library, readable) = tokio::join!(
        control::require_pool_library(tr, namespace, pool, serial),
        control::tape_import::require_app_pool_readable(tr, namespace, pool),
    );
    library?;
    readable
}

// Bound to the transaction and single loaded volume of a queued read window.
struct QueuedVolumeScan<'a> {
    transaction: &'a Transaction,
    volume: Uuid,
    scan: VolumeScan,
    serial: String,
}

impl<'a> QueuedVolumeScan<'a> {
    async fn capture(transaction: &'a Transaction, volume: Uuid) -> Result<Self> {
        let (scan, serial) = require_ready_volume_with_serial(transaction, volume, None).await?;
        Ok(Self {
            transaction,
            volume,
            scan,
            serial,
        })
    }

    fn for_copy(&self, tr: &Transaction, copy: &PhysicalCopy) -> Result<(VolumeScan, &str)> {
        if !std::ptr::eq(self.transaction, tr) || copy.volume_id != self.volume {
            return Err(CatalogError::Corrupt("排队副本与已校验的卷读版本不同"));
        }
        Ok((self.scan, &self.serial))
    }
}

async fn ready_scan_for_copy_at<'a>(
    tr: &Transaction,
    copy: &PhysicalCopy,
    queued: Option<&'a QueuedVolumeScan<'_>>,
) -> Result<(VolumeScan, Cow<'a, str>)> {
    match queued {
        Some(queued) => queued
            .for_copy(tr, copy)
            .map(|(scan, serial)| (scan, Cow::Borrowed(serial))),
        None => require_ready_volume_with_serial(tr, copy.volume_id, None)
            .await
            .map(|(scan, serial)| (scan, Cow::Owned(serial))),
    }
}

pub(super) async fn require_serving_copy_at(
    tr: &Transaction,
    namespace: Uuid,
    copy: &PhysicalCopy,
) -> Result<VolumePlacement> {
    require_serving_copy_with_scan_at(tr, namespace, copy, None).await
}

async fn require_serving_copy_with_scan_at(
    tr: &Transaction,
    namespace: Uuid,
    copy: &PhysicalCopy,
    queued: Option<&QueuedVolumeScan<'_>>,
) -> Result<VolumePlacement> {
    let (ready, placement) = tokio::join!(
        ready_scan_for_copy_at(tr, copy, queued),
        control::verified_placement(tr, copy.volume_id),
    );
    let (baseline, serial) = ready?;
    let placement = placement?.ok_or(CatalogError::Corrupt("当前副本缺少卷放置"))?;
    if placement.namespace != namespace {
        return Err(CatalogError::Corrupt("当前副本与命名空间归属不一致"));
    }
    if serial != placement.library_serial {
        return Err(CatalogError::Corrupt("卷扫描带库序列号与放置不一致"));
    }
    if copy.volume_generation > baseline.generation
        && tr.get(&namespace_key(namespace), true).await?.as_deref()
            == Some(&[NamespaceState::Active as u8][..])
    {
        if copy.volume_scan_id != baseline.id
            || routing::require_active_namespace(tr, &serial).await? != namespace
        {
            return Err(CatalogError::Corrupt("活动副本与扫描或带库路由不一致"));
        }
        let index = active_volume::observed_copy_index_at(
            tr,
            &serial,
            copy.volume_id,
            copy.volume_generation,
        )
        .await?
        .ok_or(CatalogError::Incomplete)?;
        if index.volume_uuid != copy.volume_id || index.generation != copy.volume_generation {
            return Err(CatalogError::Corrupt("活动副本与已观察索引不一致"));
        }
    } else if baseline
        != (VolumeScan {
            generation: copy.volume_generation,
            id: copy.volume_scan_id,
        })
    {
        // The same transaction already verified the exact baseline above.
        return Err(CatalogError::Incomplete);
    }
    Ok(placement)
}

// Original deferred body source, including a metadata publication that
// independently binds a new logical copy to the same immutable body.
#[cfg(feature = "fdb")]
pub(super) async fn deferred_serving_source_at(
    tr: &Transaction,
    namespace: Uuid,
    file: Uuid,
    copy_id: Uuid,
    copy: &PhysicalCopy,
) -> Result<(
    VolumePlacement,
    reservation::DeferredBodySource,
    Option<crate::ltfs::recovery::IndexSourceIdentity>,
)> {
    match deferred_serving_source_with_scan_at(tr, namespace, file, copy_id, copy, None).await? {
        DeferredServingSource::Canonical(source) => Ok(source),
        DeferredServingSource::LivePaged => Err(CatalogError::Incomplete),
    }
}

#[cfg(feature = "fdb")]
enum DeferredServingSource {
    Canonical(
        (
            VolumePlacement,
            reservation::DeferredBodySource,
            Option<crate::ltfs::recovery::IndexSourceIdentity>,
        ),
    ),
    LivePaged,
}

#[cfg(feature = "fdb")]
async fn deferred_serving_source_with_scan_at(
    tr: &Transaction,
    namespace: Uuid,
    file: Uuid,
    copy_id: Uuid,
    copy: &PhysicalCopy,
    queued: Option<&QueuedVolumeScan<'_>>,
) -> Result<DeferredServingSource> {
    let (ready, placement, deferred) = tokio::join!(
        ready_scan_for_copy_at(tr, copy, queued),
        control::verified_placement(tr, copy.volume_id),
        reservation::classify_deferred_body_source_at(tr, namespace, file, copy_id, copy),
    );
    let (scan, serial) = ready?;
    let placement = placement?.ok_or(CatalogError::Incomplete)?;
    let deferred = match deferred? {
        reservation::DeferredBodyResolution::Canonical(source) => source,
        reservation::DeferredBodyResolution::LivePaged => {
            if placement.namespace != namespace
                || placement.library_serial != serial
                || copy.volume_scan_id != scan.id
            {
                return Err(CatalogError::Corrupt("分页正文原卷与扫描不同"));
            }
            return Ok(DeferredServingSource::LivePaged);
        }
    };
    if placement.namespace != namespace
        || placement.library_serial != serial
        || deferred.receipt.library_serial != serial
        || deferred.receipt.pool_id != Some(placement.pool_id)
        || routing::require_active_namespace(tr, &serial).await? != namespace
        || copy.volume_scan_id != scan.id
        || deferred.baseline.generation < scan.generation
    {
        return Err(CatalogError::Corrupt("延迟正文来源卷、扫描或活动路由不同"));
    }
    let (index, baseline) = if deferred.baseline.generation == scan.generation {
        let identity = index_evidence::require_identity(tr, copy.volume_id, scan).await?;
        (ActiveIndexIdentity::from(identity.head()), Some(identity))
    } else {
        let index = active_volume::observed_deferred_base_at(
            tr,
            &serial,
            copy.volume_id,
            deferred.baseline.generation,
        )
        .await?
        .ok_or(CatalogError::Incomplete)?;
        (index, None)
    };
    if index != deferred.baseline {
        return Err(CatalogError::Corrupt("延迟正文来源的原物理基线不同"));
    }
    let raw_node = tr
        .get(&node_key(namespace, file), false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let node = decode_node(&raw_node)?;
    let raw_reverse = tr
        .get(
            &volume_key(
                copy.volume_id,
                copy.volume_scan_id,
                namespace,
                file,
                copy_id,
            ),
            false,
        )
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if node.kind != NodeKind::File
        || (deferred.inherited_copy.is_none()
            && (node.parent != deferred.receipt.parent
                || node.name != deferred.receipt.name
                || node.attributes.as_ref().map(NodeAttributes::digest)
                    != deferred.receipt.metadata_digest))
        || raw_reverse.as_ref() != deferred.reverse_record(copy)?
    {
        return Err(CatalogError::Corrupt("延迟正文原发布 inode 或卷倒排不同"));
    }
    Ok(DeferredServingSource::Canonical((
        placement, deferred, baseline,
    )))
}

#[cfg(feature = "fdb")]
impl reservation::DeferredBodySource {
    pub(super) fn reverse_record(&self, copy: &PhysicalCopy) -> Result<Vec<u8>> {
        let mut expected_reverse = copy.version.to_be_bytes().to_vec();
        if self.inherited_copy.is_some() {
            expected_reverse.extend_from_slice(&Sha256::digest(encode_physical_copy(copy)?));
        } else {
            expected_reverse.extend_from_slice(&receipt_fingerprint(&self.receipt));
        }
        Ok(expected_reverse)
    }
}

/// The typed directory proves canonical member bytes independently.
/// Verify the same physical baseline and placement as an ordinary deferred
/// source without requiring unpublished canonical inode and reverse rows.
#[cfg(feature = "fdb")]
pub(super) async fn verify_deferred_body_baseline_at(
    tr: &Transaction,
    source: &reservation::DeferredBodySource,
) -> Result<(
    VolumePlacement,
    Option<crate::ltfs::recovery::IndexSourceIdentity>,
)> {
    let copy = source.copy()?;
    let receipt = &source.receipt;
    let namespace = receipt.namespace;
    let (ready, placement) = tokio::join!(
        ready_scan_for_copy_at(tr, &copy, None),
        control::verified_placement(tr, copy.volume_id),
    );
    let (scan, serial) = ready?;
    let placement = placement?.ok_or(CatalogError::Incomplete)?;
    if placement.namespace != namespace
        || placement.library_serial != serial
        || receipt.library_serial != serial
        || receipt.pool_id != Some(placement.pool_id)
        || routing::require_active_namespace(tr, &serial).await? != namespace
        || copy.volume_scan_id != scan.id
        || source.baseline.generation < scan.generation
    {
        return Err(CatalogError::Corrupt("分页正文来源卷、扫描或活动路由不同"));
    }
    let (index, baseline) = if source.baseline.generation == scan.generation {
        let identity = index_evidence::require_identity(tr, copy.volume_id, scan).await?;
        (ActiveIndexIdentity::from(identity.head()), Some(identity))
    } else {
        (
            active_volume::observed_deferred_base_at(
                tr,
                &serial,
                copy.volume_id,
                source.baseline.generation,
            )
            .await?
            .ok_or(CatalogError::Incomplete)?,
            None,
        )
    };
    if index != source.baseline {
        return Err(CatalogError::Corrupt("分页正文来源原物理基线不同"));
    }
    Ok((placement, baseline))
}

impl ManagedCatalog {
    async fn hydrate_resolved(
        &self,
        namespace: Uuid,
        resolved: Option<ResolvedPath>,
    ) -> Result<Option<ResolvedPath>> {
        let Some(mut resolved) = resolved else {
            return Ok(None);
        };
        let attributes = match &mut resolved {
            ResolvedPath::Directory { attributes, .. } | ResolvedPath::File { attributes, .. } => {
                attributes
            }
        };
        if let Some(reference) = attributes.take() {
            *attributes = Some(self.hydrate_attributes(namespace, reference).await?);
        }
        Ok(Some(resolved))
    }

    /// Build a read plan from the shared logical catalog and an exact local
    /// index cache. A ready scan can change after this returns; the executor
    /// must still hold owner/PR qualification and revalidate media identity
    /// before issuing tape I/O.
    pub async fn resolve_read(
        &self,
        namespace: Uuid,
        path: &[u8],
        cache_path: &Path,
    ) -> Result<Option<ResolvedRead>> {
        let Some(resolved) = self.resolve_path(namespace, path).await? else {
            return Ok(None);
        };
        let ResolvedPath::File { ref copy, .. } = resolved else {
            return Err(CatalogError::Invalid("目录不能作为普通文件读取"));
        };
        if matches!(copy.origin, CopyOrigin::DeferredBody { .. }) {
            return Err(CatalogError::Incomplete);
        }
        let scan = VolumeScan {
            generation: copy.volume_generation,
            id: copy.volume_scan_id,
        };
        let cache = self
            .open_volume_cache(copy.volume_id, scan, cache_path)
            .await?;
        plan_read(resolved, path, &cache).map(Some)
    }

    /// Resolve through the active physical-library route and bind the local
    /// extent cache to the same FDB version as the published file and index.
    /// Device owner/PR and mounted-medium identity are checked by the executor.
    pub async fn resolve_active_read(
        &self,
        serial: &str,
        path: &[u8],
        cache_path: &Path,
    ) -> Result<Option<ResolvedRead>> {
        Ok(self
            .resolve_active_read_at(serial, path, cache_path, None)
            .await?
            .map(|resolved| resolved.read))
    }

    /// Bind a content read plan to the exact active route and owner epoch in
    /// the same FDB read version as the file, copy and source index identity.
    /// This is a metadata plan only: the executor must recheck Raft/PR/owner
    /// and the current medium head before issuing tape I/O.
    pub async fn resolve_active_read_for_owner(
        &self,
        serial: &str,
        path: &[u8],
        cache_path: &Path,
        route: ActiveLibraryRoute,
        owner_epoch: u64,
    ) -> Result<Option<ResolvedActiveRead>> {
        self.resolve_active_read_at(serial, path, cache_path, Some((route, owner_epoch)))
            .await
    }

    async fn resolve_active_read_at(
        &self,
        serial: &str,
        path: &[u8],
        cache_path: &Path,
        owner: Option<(ActiveLibraryRoute, u64)>,
    ) -> Result<Option<ResolvedActiveRead>> {
        let Some(source) = self
            .resolve_active_read_source_at(
                serial,
                path,
                owner.map(|(route, round)| (route, ReadCatalogFence::Library(round))),
            )
            .await?
        else {
            return Ok(None);
        };
        #[cfg(feature = "fdb")]
        if matches!(source.copy().origin, CopyOrigin::DeferredBody { .. }) {
            let layout = source
                .body_layout(self, body_layouts::MAX_READ_LAYOUT_BYTES)
                .await?
                .ok_or(CatalogError::Incomplete)?;
            return source.plan_from_layout(&layout).map(Some);
        }
        source.plan_read(cache_path).map(Some)
    }

    /// Resolve the published file and exact index source before a local cache
    /// exists. Route, owner, copy and source share one FDB read version.
    pub async fn resolve_active_read_source_for_owner(
        &self,
        serial: &str,
        path: &[u8],
        route: ActiveLibraryRoute,
        owner_epoch: u64,
    ) -> Result<Option<ActiveReadSource>> {
        self.resolve_active_read_source_at(
            serial,
            path,
            Some((route, ReadCatalogFence::Library(owner_epoch))),
        )
        .await
    }

    pub(crate) async fn resolve_active_read_source_for_drive(
        &self,
        serial: &str,
        path: &[u8],
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
    ) -> Result<Option<ActiveReadSource>> {
        self.resolve_active_read_source_at(
            serial,
            path,
            Some((route, ReadCatalogFence::Drive(owner))),
        )
        .await
    }

    /// Physical order hints for a bounded prefix of pending whole GETs.
    /// Resolve the objects at one catalog version, retaining the verified
    /// prefix of a wider window when at least the default window succeeded.
    /// Each executor still
    /// performs ordinary admission and verifies its own current body plan.
    pub(crate) async fn queued_read_plans(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
        pool: Uuid,
        requests: &[(&str, (Uuid, u64), u64)],
        budget: (u64, tokio::time::Instant),
    ) -> Option<Vec<VerifiedPhysicalPlan>> {
        if requests.is_empty() || requests.len() > QUEUED_READ_WINDOW {
            return None;
        }
        use futures_util::stream::{FuturesOrdered, StreamExt};
        let requested = requests.len();
        let mut plans = Vec::with_capacity(requested);
        let (maximum_bytes, deadline) = budget;
        let _ = tokio::time::timeout_at(deadline, async {
            let tr = self.db.create_trx().ok()?;
            let (namespace, scan) = tokio::try_join!(
                drive_ownership::require_at(&tr, serial, route, owner),
                QueuedVolumeScan::capture(&tr, owner.volume),
            )
            .ok()?;
            require_readable_pool_at(&tr, namespace, serial, pool)
                .await
                .ok()?;
            let mut pending: FuturesOrdered<_> = requests
                .iter()
                .map(|&(path, object, length)| {
                    let tr = &tr;
                    let scan = &scan;
                    async move {
                        let components = path_components(path.as_bytes()).ok()?;
                        if path_pool(&components).ok()? != pool {
                            return None;
                        }
                        let resolved = resolve_read_path_with_scan_at(
                            tr,
                            namespace,
                            components,
                            false,
                            Some(scan),
                        )
                        .await
                        .ok()??;
                        let ResolvedPath::File {
                            id,
                            ref head,
                            ref copy,
                            ref placement,
                            ..
                        } = resolved
                        else {
                            return None;
                        };
                        if (id, head.version) != object
                            || head.size != length
                            || copy.volume_id != owner.volume
                            || placement.pool_id != pool
                            || placement.library_serial != serial
                            || copy.media.is_some()
                            || !matches!(copy.content_digest, ContentDigest::Sha256(_))
                        {
                            return None;
                        }
                        let source = read_source_core_at(
                            tr,
                            serial,
                            path.as_bytes(),
                            resolved,
                            None,
                            Some(scan),
                        )
                        .await
                        .ok()?;
                        if source.needs_marker_upgrade() {
                            return None;
                        }
                        body_layouts::require_copy_not_quarantined_at(tr, source.layout_binding()?)
                            .await
                            .ok()?;
                        source
                            .prepare_inline_body_plan(self, maximum_bytes)
                            .await
                            .ok()?
                    }
                })
                .collect();
            // Preserve completed FIFO evidence if a later lookup fails or
            // the shared deadline expires. Each plan binds immutable data.
            while let Some(Some(plan)) = pending.next().await {
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                plans.push(plan);
            }
            Some(())
        })
        .await;
        (plans.len() >= requested.min(DEFAULT_QUEUED_READ_WINDOW)).then_some(plans)
    }

    async fn resolve_active_read_source_at(
        &self,
        serial: &str,
        path: &[u8],
        owner: Option<(ActiveLibraryRoute, ReadCatalogFence<'_>)>,
    ) -> Result<Option<ActiveReadSource>> {
        control::validate_physical_serial(serial)?;
        let components = path_components(path)?;
        let tr = self.db.create_trx()?;
        let namespace = if let Some((route, fence)) = owner {
            fence.namespace(&tr, serial, route).await?
        } else {
            routing::require_active_namespace(&tr, serial).await?
        };
        let source = Self::active_read_source_at(
            &tr,
            namespace,
            serial,
            path,
            components,
            owner.map(|(_, fence)| fence),
        )
        .await?;
        drop(tr);
        self.hydrate_read_source(namespace, source).await
    }

    /// Read the current source, volume head and drive fence from one snapshot.
    pub(crate) async fn closing_loaded_read_snapshot(
        &self,
        serial: &str,
        path: &[u8],
        barcode: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
    ) -> Result<(Option<ActiveReadSource>, Option<ActiveLoadedVolumeHead>)> {
        control::validate_physical_serial(serial)?;
        let components = path_components(path)?;
        let tr = self.db.create_trx()?;
        let fence = ReadCatalogFence::Drive(owner);
        let namespace = fence.namespace(&tr, serial, route).await?;
        let (source, head) = tokio::try_join!(
            Self::active_read_source_at(&tr, namespace, serial, path, components, Some(fence)),
            Self::loaded_volume_head_at(&tr, serial, barcode, namespace, fence),
        )?;
        drop(tr);
        // Immutable attribute blobs are verified against the reference
        // selected by the snapshot before comparing the resulting source.
        Ok((self.hydrate_read_source(namespace, source).await?, head))
    }

    async fn hydrate_read_source(
        &self,
        namespace: Uuid,
        source: Option<ActiveReadSource>,
    ) -> Result<Option<ActiveReadSource>> {
        let Some(source) = source else {
            return Ok(None);
        };
        let resolved = self
            .hydrate_resolved(namespace, Some(source.resolved))
            .await?
            .expect("resolved path");
        Ok(Some(ActiveReadSource { resolved, ..source }))
    }

    async fn active_read_source_at(
        tr: &Transaction,
        namespace: Uuid,
        serial: &str,
        path: &[u8],
        components: Vec<&[u8]>,
        fence: Option<ReadCatalogFence<'_>>,
    ) -> Result<Option<ActiveReadSource>> {
        require_pool_path_at(tr, namespace, serial, &components).await?;
        let Some(resolved) = resolve_read_path_at(tr, namespace, components, true).await? else {
            return Ok(None);
        };
        let ResolvedPath::File {
            ref copy,
            ref placement,
            ..
        } = resolved
        else {
            return Err(CatalogError::Invalid("目录不能作为普通文件读取"));
        };
        if copy
            .media
            .as_ref()
            .is_some_and(|media| media.native_symlink)
        {
            return Err(CatalogError::Invalid("原生符号链接不能作为普通文件读取"));
        }
        if placement.library_serial != serial {
            return Err(CatalogError::Corrupt("活动文件副本与带库路由不一致"));
        }
        if let Some(fence) = fence {
            fence.require_volume(copy.volume_id)?;
        }
        read_source_at(tr, serial, path, resolved).await.map(Some)
    }

    /// Finish only the original published SDK overlay. Its actual saved page
    /// and receipt drive the existing finalization/materialization protocol.
    pub(crate) async fn materialize_legacy_layout_source(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        source: &ActiveReadSource,
    ) -> Result<()> {
        let metadata = source.metadata();
        let tr = self.db.create_trx()?;
        let namespace = routing::require_runtime_active_owner(&tr, serial, route, owner).await?;
        let (locator, receipt, _) = published_file_receipt_at(&tr, namespace, metadata.id)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if receipt.copy_id != metadata.head.copy_id
            || locator.volume != metadata.copy.volume_id
            || locator.generation != source.source.generation
        {
            return Err(CatalogError::Incomplete);
        }
        active_batch::require_declared_layout_at(&tr, locator, &receipt, source.source).await?;
        drop(tr);
        let status = self
            .active_batch_status(serial, locator.volume, locator.generation)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if !status.published || status.batch_id != locator.batch_id || status.pages > 512 {
            return Err(CatalogError::Incomplete);
        }
        for page in 0..status.pages {
            let original = self
                .sealed_active_batch_page(
                    serial,
                    owner,
                    locator.volume,
                    locator.generation,
                    locator.batch_id,
                    page,
                )
                .await?;
            if !original
                .files
                .iter()
                .any(|(saved, _)| receipt_fingerprint(saved) == receipt_fingerprint(&receipt))
            {
                continue;
            }
            match self
                .finalize_published_active_batch_page(
                    serial,
                    owner,
                    locator.volume,
                    locator.generation,
                    locator.batch_id,
                    page,
                )
                .await?
            {
                ActiveFinalizationOutcome::Finalized
                | ActiveFinalizationOutcome::AlreadyFinalized => {}
                ActiveFinalizationOutcome::StaleOwner => return Err(CatalogError::OwnerFenced),
                _ => return Err(CatalogError::Incomplete),
            }
            return match self
                .materialize_published_active_file(serial, owner, locator.batch_id, page, &receipt)
                .await?
            {
                ActiveMaterializationOutcome::Materialized
                | ActiveMaterializationOutcome::AlreadyMaterialized => Ok(()),
                ActiveMaterializationOutcome::StaleOwner => Err(CatalogError::OwnerFenced),
                _ => Err(CatalogError::Incomplete),
            };
        }
        Err(CatalogError::Incomplete)
    }

    /// A readable managed namespace can answer `None` only after its import
    /// has been sealed. Pending scans and unavailable physical copies return an
    /// error, so callers cannot turn them into a false 404.
    pub async fn resolve_path(&self, namespace: Uuid, path: &[u8]) -> Result<Option<ResolvedPath>> {
        let components = path_components(path)?;
        let tr = self.db.create_trx()?;
        let resolved = if tr.get(&namespace_key(namespace), true).await?.as_deref()
            == Some(&[NamespaceState::Active as u8][..])
        {
            resolve_active_path_at(&tr, namespace, components).await?
        } else {
            resolve_path_at(&tr, namespace, components, true).await?
        };
        drop(tr);
        self.hydrate_resolved(namespace, resolved).await
    }

    /// Resolve a serving path through its active library route. Route proof,
    /// namespace state and inode/copy rows share one FDB read version.
    pub async fn resolve_active_path(
        &self,
        serial: &str,
        path: &[u8],
    ) -> Result<Option<ResolvedPath>> {
        self.resolve_active_path_with_route(serial, path, None)
            .await
    }

    /// Refuse a new Active route in a running reader until its configuration
    /// and cutover barrier have been revalidated by a fresh process.
    pub async fn resolve_active_path_for_route(
        &self,
        serial: &str,
        path: &[u8],
        expected: ActiveLibraryRoute,
    ) -> Result<Option<ResolvedPath>> {
        self.resolve_active_path_with_route(serial, path, Some(expected))
            .await
    }

    /// Query core catalog rows without hydrating opaque xattrs. Used by stat
    /// and directory enumeration; full-attribute queries remain explicit.
    pub async fn resolve_active_metadata_for_route(
        &self,
        serial: &str,
        path: &[u8],
        expected: ActiveLibraryRoute,
    ) -> Result<Option<ResolvedPath>> {
        control::validate_physical_serial(serial)?;
        let components = path_components(path)?;
        let tr = self.db.create_trx()?;
        let namespace =
            routing::require_expected_active_namespace(&tr, serial, Some(expected)).await?;
        Self::active_metadata_at(&tr, namespace, serial, components).await
    }

    /// Obtain ordinary GET metadata and, when present, its qualified loaded
    /// owner from the same snapshot. Responses without a body skip drive
    /// admission.
    pub(crate) async fn admit_loaded_object_read(
        &self,
        serial: &str,
        path: &[u8],
        route: ActiveLibraryRoute,
        logical_library: Option<Uuid>,
        drives: &[&str],
        needs_drive: impl FnOnce(&ResolvedPath) -> bool,
    ) -> Result<(Option<ResolvedPath>, Result<Option<DriveReadOwner>>)> {
        control::validate_physical_serial(serial)?;
        let components = path_components(path)?;
        let pool = path_pool(&components)?;
        let tr = self.db.create_trx()?;
        let namespace =
            routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        let ((), metadata) = tokio::try_join!(
            control::logical_libraries::require_business_pool_scope_at(
                &tr,
                namespace,
                serial,
                pool,
                logical_library
            ),
            Self::active_metadata_at(&tr, namespace, serial, components),
        )?;
        if drives.is_empty() || !metadata.as_ref().is_some_and(needs_drive) {
            return Ok((metadata, Ok(None)));
        }
        let loaded = async {
            let Some(ResolvedPath::File {
                copy, placement, ..
            }) = &metadata
            else {
                return Ok(None);
            };
            for drive in drives {
                control::validate_physical_serial(drive)?;
            }
            drive_ownership::require_readable_at(&tr, namespace, serial).await?;
            let mut matching = Self::loaded_read_owners_at(&tr, namespace, serial, drives)
                .await?
                .into_iter()
                .flatten()
                .filter(|owner| owner.volume == copy.volume_id);
            let Some(owner) = matching.next() else {
                return Ok(None);
            };
            if matching.next().is_some() {
                return Err(CatalogError::Corrupt("目标卷出现多台驱动器绑定"));
            }
            if placement.namespace != namespace {
                return Err(CatalogError::Corrupt("已装载卷的副本不属于当前命名空间"));
            }
            tokio::try_join!(
                drive_ownership::require_read_role(&tr, namespace, &owner.drive),
                drive_ownership::require_pool_read_drive_at(
                    &tr,
                    namespace,
                    serial,
                    placement.pool_id,
                    &owner.drive
                )
            )?;
            Ok(Some(owner))
        }
        .await;
        Ok((metadata, loaded))
    }

    async fn active_metadata_at(
        tr: &Transaction,
        namespace: Uuid,
        serial: &str,
        components: Vec<&[u8]>,
    ) -> Result<Option<ResolvedPath>> {
        let pool = require_pool_path_at(tr, namespace, serial, &components).await?;
        let resolved = resolve_read_path_at(tr, namespace, components, false).await?;
        if let Some(ResolvedPath::File { placement, .. }) = &resolved
            && (placement.pool_id != pool || placement.library_serial != serial)
        {
            return Err(CatalogError::Corrupt("文件副本与池路径或带库归属不一致"));
        }
        Ok(resolved)
    }

    /// Capture the node/version and its exact immutable attribute reference in
    /// one read version, then hydrate only that reference within the RAM budget.
    pub async fn resolve_active_attributes_for_route(
        &self,
        serial: &str,
        path: &[u8],
        expected: ActiveLibraryRoute,
        max_bytes: usize,
    ) -> Result<Option<ResolvedPath>> {
        if max_bytes == 0 {
            return Err(CatalogError::Invalid("节点属性读取预算必须大于零"));
        }
        control::validate_physical_serial(serial)?;
        let components = path_components(path)?;
        let tr = self.db.create_trx()?;
        let namespace =
            routing::require_expected_active_namespace(&tr, serial, Some(expected)).await?;
        let pool = require_pool_path_at(&tr, namespace, serial, &components).await?;
        let resolved = resolve_read_path_at(&tr, namespace, components, true).await?;
        if let Some(ResolvedPath::File { placement, .. }) = &resolved
            && (placement.pool_id != pool || placement.library_serial != serial)
        {
            return Err(CatalogError::Corrupt("文件属性与池路径或带库归属不一致"));
        }
        let attributes = match &resolved {
            None => return Ok(None),
            Some(
                ResolvedPath::Directory { attributes, .. } | ResolvedPath::File { attributes, .. },
            ) => attributes.as_ref().ok_or(CatalogError::Incomplete)?,
        };
        let len = attributes
            .bytes()
            .map(|bytes| bytes.len())
            .or_else(|| attributes.manifest().map(|manifest| manifest.len as usize))
            .ok_or(CatalogError::Corrupt("节点属性没有内容或引用"))?;
        if len > max_bytes {
            return Err(CatalogError::Invalid("节点属性超过读取字节预算"));
        }
        drop(tr);
        self.hydrate_resolved(namespace, resolved).await
    }

    async fn resolve_active_path_with_route(
        &self,
        serial: &str,
        path: &[u8],
        expected: Option<ActiveLibraryRoute>,
    ) -> Result<Option<ResolvedPath>> {
        control::validate_physical_serial(serial)?;
        let components = path_components(path)?;
        let tr = self.db.create_trx()?;
        let namespace = routing::require_expected_active_namespace(&tr, serial, expected).await?;
        if expected.is_some() {
            require_pool_path_at(&tr, namespace, serial, &components).await?;
        }
        let resolved = resolve_read_path_at(&tr, namespace, components, true).await?;
        drop(tr);
        self.hydrate_resolved(namespace, resolved).await
    }

    /// Resolve the directory and its bounded page under the same active-route
    /// read version, so a route change cannot expose an old namespace page.
    pub async fn list_active_children(
        &self,
        serial: &str,
        path: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Option<Page<Child>>> {
        self.list_active_children_with_route(serial, path, after, limit, None)
            .await
    }

    pub async fn list_active_children_for_route(
        &self,
        serial: &str,
        path: &[u8],
        after: Option<&[u8]>,
        limit: usize,
        expected: ActiveLibraryRoute,
    ) -> Result<Option<Page<Child>>> {
        self.list_active_children_with_route(serial, path, after, limit, Some(expected))
            .await
    }

    async fn list_active_children_with_route(
        &self,
        serial: &str,
        path: &[u8],
        after: Option<&[u8]>,
        limit: usize,
        expected: Option<ActiveLibraryRoute>,
    ) -> Result<Option<Page<Child>>> {
        control::validate_physical_serial(serial)?;
        let components = path_components(path)?;
        if !(1..=100).contains(&limit) {
            return Err(CatalogError::Invalid("活动目录分页大小必须在 1..=100"));
        }
        let tr = self.db.create_trx()?;
        let namespace = routing::require_expected_active_namespace(&tr, serial, expected).await?;
        if expected.is_some() {
            require_pool_path_at(&tr, namespace, serial, &components).await?;
        }
        let parent = match resolve_active_path_at_mode(&tr, namespace, components, false).await? {
            Some(ResolvedPath::Directory { id, .. }) => id,
            Some(ResolvedPath::File { .. }) => {
                return Err(CatalogError::Invalid("文件不能作为目录列出"));
            }
            None => return Ok(None),
        };
        let prefix = child_prefix(namespace, parent);
        if let Some(cursor) = after
            && (!cursor.starts_with(&prefix)
                || decode_name(&cursor[prefix.len()..]).is_err()
                || cursor.len() > prefix.len() + 2 * MAX_NAME + 2)
        {
            return Err(CatalogError::Invalid("目录分页游标无效"));
        }
        Ok(Some(
            list_active_children_at(&tr, namespace, parent, after, limit).await?,
        ))
    }
}

fn plan_read(
    resolved: ResolvedPath,
    path: &[u8],
    cache: &VolumeExtentCache,
) -> Result<ResolvedRead> {
    let ResolvedPath::File {
        id,
        head,
        copy,
        placement,
        attributes,
        ..
    } = resolved
    else {
        return Err(CatalogError::Invalid("目录不能作为普通文件读取"));
    };
    if copy
        .media
        .as_ref()
        .is_some_and(|media| media.native_symlink)
    {
        return Err(CatalogError::Invalid("原生符号链接不能作为普通文件读取"));
    }
    let logical = std::str::from_utf8(path)
        .map_err(|_| CatalogError::Invalid("LTFS 路径必须为 UTF-8"))?
        .strip_prefix('/')
        .ok_or(CatalogError::Invalid("目录路径必须以 / 开头"))?;
    let indexed_file = |uid| {
        cache
            .file_by_uid(uid)
            .map_err(|error| CatalogError::Cache(error.to_string()))?
            .ok_or(CatalogError::Corrupt("已确认索引中缺少副本对应的 UID"))
    };
    let (uid, physical) = if let Some(media) = &copy.media {
        // An imported logical path includes its pool namespace, while the
        // immutable provenance names the actual data object on this tape.
        // EE aliases point directly to their verified .LTFSEE_DATA target.
        if attributes
            .as_ref()
            .and_then(NodeAttributes::meta)
            .is_some_and(|meta| meta.file_uid != media.logical_file_uid)
        {
            return Err(CatalogError::Corrupt("逻辑属性与副本来源 UID 不一致"));
        }
        let indexed = indexed_file(media.logical_file_uid)?;
        if media.ee_alias != indexed.symlink.is_some() {
            return Err(CatalogError::Corrupt("副本来源与索引别名类型不一致"));
        }
        // Check the published data UID independently of the alias. A dangling
        // path must not hide a missing UID behind a generic cache error.
        let (uid, physical) = if let Some(target) = indexed.symlink.as_deref() {
            let data = indexed_file(copy.ltfs_file_uid)?;
            if crate::ltfs::volume::resolve_symlink(&indexed.path, target).as_deref()
                != Some(data.path.as_str())
            {
                return Err(CatalogError::Corrupt("卷内符号链接与已确认正文 UID 不一致"));
            }
            (copy.ltfs_file_uid, data)
        } else {
            (media.logical_file_uid, indexed)
        };
        if physical.length != 0 && physical.extents.is_empty() {
            return Err(CatalogError::Cache("非空文件缺少物理 extent".into()));
        }
        if physical.path != media.physical_path || physical.symlink.is_some() {
            return Err(CatalogError::Corrupt("物理缓存与已确认副本数据路径不一致"));
        }
        (uid, physical)
    } else {
        let prefix = format!("{}/", placement.pool_id);
        logical
            .strip_prefix(&prefix)
            .ok_or(CatalogError::Corrupt("活动副本缺少池内路径"))?;
        // The source construct and UID describe immutable data. Its original
        // name need not match the current logical namespace after a rename.
        let physical = indexed_file(copy.ltfs_file_uid)?;
        if physical.symlink.is_some() {
            return Err(CatalogError::Corrupt("活动数据副本不能指向符号链接"));
        }
        (copy.ltfs_file_uid, physical)
    };
    if uid != copy.ltfs_file_uid || physical.length != copy.size {
        return Err(CatalogError::Corrupt(
            "逻辑目录与已确认 LTFS 路径的 UID 或长度不一致",
        ));
    }
    Ok(ResolvedRead {
        id,
        head,
        copy: *copy,
        placement,
        physical,
        attributes,
    })
}

// The deterministic pool root supplies speculative lookup keys only. The
// live directory edge, inode and directory head still decide which leaf
// result is admissible in the same read version.
pub(super) async fn resolve_read_path_at(
    tr: &Transaction,
    namespace: Uuid,
    components: Vec<&[u8]>,
    load_attributes: bool,
) -> Result<Option<ResolvedPath>> {
    resolve_read_path_with_scan_at(tr, namespace, components, load_attributes, None).await
}

async fn resolve_read_path_with_scan_at(
    tr: &Transaction,
    namespace: Uuid,
    components: Vec<&[u8]>,
    load_attributes: bool,
    queued: Option<&QueuedVolumeScan<'_>>,
) -> Result<Option<ResolvedPath>> {
    if let [pool_name, name] = components.as_slice()
        && let Ok(pool) = Uuid::try_parse_ascii(pool_name)
    {
        let hint = import_materialize::import_inode(namespace, pool, "/");
        let (parent, leaf) = tokio::join!(
            resolve_path_at_mode(tr, namespace, vec![*pool_name], true, false),
            resolve_read_child_at(tr, namespace, hint, name, load_attributes, queued),
        );
        return match parent? {
            Some(ResolvedPath::Directory { id, .. }) if id == hint => leaf,
            Some(ResolvedPath::Directory { id, .. }) => {
                resolve_read_child_at(tr, namespace, id, name, load_attributes, queued).await
            }
            Some(ResolvedPath::File { .. }) => Err(CatalogError::Invalid("路径中间分量不是目录")),
            None => Ok(None),
        };
    }
    resolve_active_path_with_scan_at(tr, namespace, components, load_attributes, queued).await
}

async fn resolve_read_child_at(
    tr: &Transaction,
    namespace: Uuid,
    parent: Uuid,
    name: &[u8],
    load_attributes: bool,
    queued: Option<&QueuedVolumeScan<'_>>,
) -> Result<Option<ResolvedPath>> {
    if let Some(candidate) =
        published_target_at(tr, namespace, parent, name, load_attributes).await?
    {
        return Ok(Some(candidate));
    }
    let Some((id, node)) = path_child_at(tr, namespace, parent, name, true).await? else {
        return Ok(None);
    };
    resolve_node_at(tr, namespace, id, node, true, queued).await
}

pub(super) async fn resolve_active_path_at(
    tr: &Transaction,
    namespace: Uuid,
    components: Vec<&[u8]>,
) -> Result<Option<ResolvedPath>> {
    resolve_active_path_at_mode(tr, namespace, components, true).await
}

pub(super) async fn resolve_active_path_at_mode(
    tr: &Transaction,
    namespace: Uuid,
    components: Vec<&[u8]>,
    load_attributes: bool,
) -> Result<Option<ResolvedPath>> {
    resolve_active_path_with_scan_at(tr, namespace, components, load_attributes, None).await
}

async fn resolve_active_path_with_scan_at(
    tr: &Transaction,
    namespace: Uuid,
    components: Vec<&[u8]>,
    load_attributes: bool,
    queued: Option<&QueuedVolumeScan<'_>>,
) -> Result<Option<ResolvedPath>> {
    if let Some((&name, parents)) = components.split_last() {
        let parent = resolve_path_at_mode(tr, namespace, parents.to_vec(), true, false).await?;
        let parent = match parent {
            Some(ResolvedPath::Directory { id, .. }) => id,
            Some(ResolvedPath::File { .. }) => {
                return Err(CatalogError::Invalid("路径中间分量不是目录"));
            }
            None => return Ok(None),
        };
        return resolve_read_child_at(tr, namespace, parent, name, load_attributes, queued).await;
    }
    resolve_path_with_scan_at(tr, namespace, components, true, queued).await
}

pub(super) async fn published_receipt_at(
    tr: &Transaction,
    namespace: Uuid,
    locator: active_batch::TargetLocator,
) -> Result<Option<(CommitReceipt, VolumePlacement)>> {
    let Some(prepared_digest) = active_batch::published_index_digest_at(tr, locator).await? else {
        return Ok(None);
    };
    let mut intent_key = requests::epoch_prefix(b'I', namespace, locator.request_epoch);
    intent_key.extend_from_slice(locator.operation.as_bytes());
    let intent = tr
        .get(&intent_key, true)
        .await?
        .ok_or(CatalogError::Corrupt("已发布活动目标缺少准入意图"))?;
    let receipt =
        requests::decode_intent(&intent, namespace, locator.request_epoch, locator.operation)?;
    if receipt.file_id != locator.file_id
        || receipt.volume_id != locator.volume
        || receipt.volume_generation != locator.generation
        || routing::require_active_namespace(tr, &receipt.library_serial).await? != namespace
        || !active_batch::target_claims_match(tr, &receipt, locator.batch_id).await?
        || !active_batch::sealed_for_index(
            tr,
            namespace,
            locator.volume,
            locator.generation,
            locator.batch_id,
            receipt.owner_epoch,
            receipt.volume_scan_id,
        )
        .await?
    {
        return Err(CatalogError::Corrupt("已发布活动目标与批次或路由不一致"));
    }
    let index_proof = async {
        let (observed_batch, index) = active_volume::observed_batch_at(
            tr,
            &receipt.library_serial,
            locator.volume,
            locator.generation,
        )
        .await?
        .ok_or(CatalogError::Corrupt("已发布活动目标缺少物理索引证据"))?;
        if observed_batch != locator.batch_id || prepared_digest != index.sha256 {
            return Err(CatalogError::Corrupt("已发布活动目标索引摘要不一致"));
        }
        Ok(())
    };
    let ((), placement) = tokio::try_join!(index_proof, async {
        // Preserve the physical proof's priority over placement errors.
        Ok(control::verified_placement(tr, locator.volume).await)
    })?;
    let placement = placement?.ok_or(CatalogError::Corrupt("已发布活动目标缺少卷放置"))?;
    if placement.namespace != namespace || placement.library_serial != receipt.library_serial {
        return Err(CatalogError::Corrupt("已发布活动目标卷放置不一致"));
    }
    Ok(Some((receipt, placement)))
}

/// A file locator selects either the existing S4 receipt or an exact typed
/// original member. Never manufacture an S4 generation for a live v9 file.
pub(super) enum PublishedFile {
    S4(active_batch::TargetLocator, CommitReceipt),
    Paged(Box<reservation::directory_overlay::typed::ReadMember>),
}

pub(super) async fn published_file_at(
    tr: &Transaction,
    namespace: Uuid,
    file_id: Uuid,
) -> Result<Option<PublishedFile>> {
    let Some(reference) = published_file_reference_at(tr, namespace, file_id).await? else {
        return Ok(None);
    };
    match reference {
        target_reference::TargetReference::S4(locator) => {
            Ok(published_receipt_at(tr, namespace, locator)
                .await?
                .map(|(receipt, _)| PublishedFile::S4(locator, receipt)))
        }
        target_reference::TargetReference::Paged(reference) => Ok(
            reservation::directory_overlay::typed::read_member_at(tr, reference)
                .await?
                .map(|member| PublishedFile::Paged(Box::new(member))),
        ),
    }
}

/// Operations that require the legacy S4 physical publication remain gated
/// until a live typed original has completed its own canonical settlement.
pub(super) async fn published_file_receipt_at(
    tr: &Transaction,
    namespace: Uuid,
    file_id: Uuid,
) -> Result<Option<(active_batch::TargetLocator, CommitReceipt, VolumePlacement)>> {
    let Some(reference) = published_file_reference_at(tr, namespace, file_id).await? else {
        return Ok(None);
    };
    let locator = reference.require_s4()?;
    Ok(published_receipt_at(tr, namespace, locator)
        .await?
        .map(|(receipt, placement)| (locator, receipt, placement)))
}

async fn published_file_reference_at(
    tr: &Transaction,
    namespace: Uuid,
    file_id: Uuid,
) -> Result<Option<target_reference::TargetReference>> {
    let key = active_batch::file_claim_key_for(namespace, file_id);
    let Some(raw) = tr.get(&key, true).await? else {
        return Ok(None);
    };
    let reference = target_reference::TargetReference::file(&key, &raw)?;
    if matches!(reference, target_reference::TargetReference::S4(locator) if locator.file_id != file_id)
    {
        return Err(CatalogError::Corrupt("活动 inode 定位记录不一致"));
    }
    Ok(Some(reference))
}

pub(super) fn candidate_head(receipt: &CommitReceipt) -> Result<FileHead> {
    let version = receipt
        .expected_version
        .unwrap_or(0)
        .checked_add(1)
        .ok_or(CatalogError::Corrupt("已发布活动目标版本溢出"))?;
    Ok(FileHead {
        version,
        size: receipt.size,
        copy_id: receipt.copy_id,
    })
}

pub(super) fn candidate_copy(receipt: &CommitReceipt, version: u64) -> PhysicalCopy {
    PhysicalCopy {
        version,
        origin: CopyOrigin::FileRequest {
            request_epoch: receipt.request_epoch,
        },
        volume_id: receipt.volume_id,
        volume_generation: receipt.volume_generation,
        volume_scan_id: receipt.volume_scan_id,
        ltfs_file_uid: receipt.ltfs_file_uid,
        size: receipt.size,
        content_digest: receipt.content_digest,
        media: None,
    }
}

pub(super) async fn published_child_id_at(
    tr: &Transaction,
    namespace: Uuid,
    parent: Uuid,
    name: &[u8],
) -> Result<Option<Uuid>> {
    let key = active_batch::path_claim_key_for(namespace, parent, name);
    let Some(raw) = tr.get(&key, true).await? else {
        return Ok(None);
    };
    let reference = target_reference::TargetReference::path(&key, &raw)?;
    if let target_reference::TargetReference::Paged(reference) = reference {
        return Ok(
            reservation::directory_overlay::typed::read_member_at(tr, reference)
                .await?
                .map(|member| member.receipt.file_id),
        );
    }
    let locator = reference.require_s4()?;
    let Some((receipt, _)) = published_receipt_at(tr, namespace, locator).await? else {
        return Ok(None);
    };
    if receipt.parent != parent || receipt.name != name {
        return Err(CatalogError::Corrupt("已发布路径与请求准入意图不一致"));
    }
    Ok(Some(locator.file_id))
}

async fn published_target_at(
    tr: &Transaction,
    namespace: Uuid,
    parent: Uuid,
    name: &[u8],
    load_attributes: bool,
) -> Result<Option<ResolvedPath>> {
    let key = active_batch::path_claim_key_for(namespace, parent, name);
    let Some(raw) = tr.get(&key, true).await? else {
        return Ok(None);
    };
    let reference = target_reference::TargetReference::path(&key, &raw)?;
    if let target_reference::TargetReference::Paged(reference) = reference {
        return Ok(
            reservation::directory_overlay::typed::read_member_at(tr, reference)
                .await?
                .map(|member| member.metadata),
        );
    }
    let locator = reference.require_s4()?;
    let Some((receipt, placement)) = published_receipt_at(tr, namespace, locator).await? else {
        return Ok(None);
    };
    if receipt.parent != parent || receipt.name != name {
        return Err(CatalogError::Corrupt("已发布路径与请求准入意图不一致"));
    }
    let attributes = if load_attributes {
        Some(
            active_batch::prepared_attributes_at(tr, locator.batch_id, &receipt)
                .await?
                .ok_or(CatalogError::Corrupt("已发布活动目标缺少文件属性"))?,
        )
    } else {
        None
    };
    let head = candidate_head(&receipt)?;
    Ok(Some(ResolvedPath::File {
        id: receipt.file_id,
        copy: Box::new(candidate_copy(&receipt, head.version)),
        head,
        placement,
        attributes,
        object_metadata: object_metadata::read_at(tr, namespace, receipt.metadata_digest).await?,
    }))
}

/// Merge at most one bounded page from the imported directory and the Active
/// target index. The cursor is always a C-key, even when the last name came
/// from a target, so retries use the same ordering across both streams.
pub(super) async fn list_active_children_at(
    tr: &Transaction,
    namespace: Uuid,
    parent: Uuid,
    after: Option<&[u8]>,
    limit: usize,
) -> Result<Page<Child>> {
    if let Some(raw) = tr.get(&node_key(namespace, parent), true).await?
        && retired_nodes::from_node_record(namespace, parent, &raw)?.is_some()
    {
        return Err(CatalogError::Invalid("目录已删除"));
    }
    let base_prefix = child_prefix(namespace, parent);
    let target_prefix = active_batch::path_claim_prefix_for(namespace, parent);
    let target_after = after.map(|cursor| {
        let mut key = target_prefix.clone();
        key.extend_from_slice(&cursor[base_prefix.len()..]);
        key
    });
    let base = read_page(tr, &base_prefix, after, limit + 1, true).await?;
    let targets = read_page(tr, &target_prefix, target_after.as_deref(), limit + 1, true).await?;
    let mut base_pos = 0;
    let mut target_pos = 0;
    let mut processed = 0;
    let mut items = Vec::with_capacity(limit);
    let mut last_suffix = None;
    let mut published = HashMap::new();
    let mut paged = HashMap::new();
    while (base_pos < base.items.len() || target_pos < targets.items.len()) && processed < limit {
        let base_suffix = base
            .items
            .get(base_pos)
            .map(|(key, _)| &key[base_prefix.len()..]);
        let target_suffix = targets
            .items
            .get(target_pos)
            .map(|(key, _)| &key[target_prefix.len()..]);
        let suffix = match (base_suffix, target_suffix) {
            (Some(base), Some(target)) => base.min(target),
            (Some(base), None) => base,
            (None, Some(target)) => target,
            (None, None) => unreachable!(),
        };
        let base_id = if base_suffix == Some(suffix) {
            let id = uuid_from(&base.items[base_pos].1)?;
            base_pos += 1;
            Some(id)
        } else {
            None
        };
        let target = if target_suffix == Some(suffix) {
            let (key, raw) = &targets.items[target_pos];
            let reference = target_reference::TargetReference::path(key, raw)?;
            target_pos += 1;
            Some(reference)
        } else {
            None
        };
        let mut id = base_id;
        let target = if let Some(target_reference::TargetReference::Paged(reference)) = target {
            let key = reference.leader();
            let group = match paged.entry(key) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => entry.insert(
                    reservation::directory_overlay::typed::read_group_at(tr, reference).await?,
                ),
            };
            if let Some(member) = group.member(tr, reference)? {
                if base_id.is_some()
                    || member.receipt.parent != parent
                    || member.receipt.name != decode_name(suffix)?
                {
                    return Err(CatalogError::Corrupt("分页目录项与原目标不同"));
                }
                id = Some(member.receipt.file_id);
            }
            None
        } else {
            target
        };
        if let Some(reference) = target {
            let locator = reference.require_s4()?;
            let key = (locator.volume, locator.generation, locator.batch_id);
            let committed = if let Some(committed) = published.get(&key) {
                *committed
            } else {
                let committed = active_batch::published_at(tr, locator).await?;
                published.insert(key, committed);
                committed
            };
            if committed {
                let (receipt, _) = published_receipt_at(tr, namespace, locator)
                    .await?
                    .ok_or(CatalogError::Corrupt("已发布目录项缺少批次证明"))?;
                if receipt.parent != parent || receipt.name != decode_name(suffix)? {
                    return Err(CatalogError::Corrupt("已发布目录项与请求准入意图不一致"));
                }
                let key = active_batch::file_claim_key_for(namespace, locator.file_id);
                let inode = tr
                    .get(&key, true)
                    .await?
                    .ok_or(CatalogError::Corrupt("已发布目录项缺少 inode 定位记录"))?;
                if target_reference::TargetReference::file(&key, &inode)?.require_s4()? != locator {
                    return Err(CatalogError::Corrupt("已发布目录项定位记录不一致"));
                }
                id = Some(locator.file_id);
            }
        }
        if let Some(id) = id {
            items.push(Child {
                name: decode_name(suffix)?,
                id,
            });
        }
        last_suffix = Some(suffix.to_vec());
        processed += 1;
    }
    let next = if base_pos < base.items.len()
        || target_pos < targets.items.len()
        || base.next.is_some()
        || targets.next.is_some()
    {
        last_suffix.map(|suffix| {
            let mut key = base_prefix;
            key.extend_from_slice(&suffix);
            key
        })
    } else {
        None
    };
    Ok(Page { items, next })
}

/// Merge the immutable imported reverse index with Active target claims at
/// one read version. The returned cursor uses the existing V-key shape.
pub(super) async fn list_active_volume_copies_at(
    tr: &Transaction,
    volume: Uuid,
    scan: VolumeScan,
    after: Option<&[u8]>,
    limit: usize,
) -> Result<Page<VolumeCopy>> {
    let base_prefix = volume_prefix(volume, scan.id);
    let target_prefix = active_batch::reverse_claim_prefix_for(volume);
    let target_after = after.map(|cursor| {
        let mut key = target_prefix.clone();
        key.extend_from_slice(&cursor[base_prefix.len()..]);
        key
    });
    let base = read_page(tr, &base_prefix, after, limit + 1, true).await?;
    let targets = read_page(tr, &target_prefix, target_after.as_deref(), limit + 1, true).await?;
    let mut base_pos = 0;
    let mut target_pos = 0;
    let mut processed = 0;
    let mut items = Vec::with_capacity(limit);
    let mut last_suffix = None;
    let mut paged = HashMap::new();
    while (base_pos < base.items.len() || target_pos < targets.items.len()) && processed < limit {
        let base_suffix = base
            .items
            .get(base_pos)
            .map(|(key, _)| &key[base_prefix.len()..]);
        let target_suffix = targets
            .items
            .get(target_pos)
            .map(|(key, _)| &key[target_prefix.len()..]);
        let suffix = match (base_suffix, target_suffix) {
            (Some(base), Some(target)) => base.min(target),
            (Some(base), None) => base,
            (None, Some(target)) => target,
            (None, None) => unreachable!(),
        };
        if suffix.len() != 48 {
            return Err(CatalogError::Corrupt("活动卷反向索引键长度"));
        }
        let namespace = uuid_from(&suffix[..16])?;
        let file_id = uuid_from(&suffix[16..32])?;
        let copy_id = uuid_from(&suffix[32..])?;
        if base_suffix == Some(suffix) {
            let value = &base.items[base_pos].1;
            if value.len() != 40 || read_u64(value) == 0 {
                return Err(CatalogError::Corrupt("卷反向索引版本或长度"));
            }
            items.push(VolumeCopy {
                namespace,
                file_id,
                copy_id,
                version: read_u64(value),
            });
            base_pos += 1;
        }
        if target_suffix == Some(suffix) {
            let (key, raw) = &targets.items[target_pos];
            let reference = target_reference::TargetReference::reverse(key, raw, volume, file_id)?;
            match reference {
                target_reference::TargetReference::S4(locator) => {
                    if let Some((receipt, _)) = published_receipt_at(tr, namespace, locator).await?
                    {
                        if receipt.copy_id != copy_id || receipt.namespace != namespace {
                            return Err(CatalogError::Corrupt("已发布卷反向索引与请求不一致"));
                        }
                        if base_suffix == Some(suffix) {
                            return Err(CatalogError::Corrupt("已发布卷副本与导入基线重复"));
                        }
                        items.push(VolumeCopy {
                            namespace,
                            file_id,
                            copy_id,
                            version: candidate_head(&receipt)?.version,
                        });
                    }
                }
                target_reference::TargetReference::Paged(reference) => {
                    let group = match paged.entry(reference.leader()) {
                        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::hash_map::Entry::Vacant(entry) => entry.insert(
                            reservation::directory_overlay::typed::read_group_at(tr, reference)
                                .await?,
                        ),
                    };
                    if let Some(member) = group.member(tr, reference)? {
                        let ResolvedPath::File {
                            id,
                            head,
                            copy,
                            placement,
                            ..
                        } = &member.metadata
                        else {
                            return Err(CatalogError::Corrupt("分页卷倒排成员不是文件"));
                        };
                        if *id != file_id
                            || head.copy_id != copy_id
                            || placement.namespace != namespace
                            || copy.volume_id != volume
                            || copy.volume_scan_id != scan.id
                            || base_suffix == Some(suffix)
                        {
                            return Err(CatalogError::Corrupt("分页卷倒排与原成员不同或重复"));
                        }
                        items.push(VolumeCopy {
                            namespace,
                            file_id,
                            copy_id,
                            version: head.version,
                        });
                    }
                }
            }
            target_pos += 1;
        }
        last_suffix = Some(suffix.to_vec());
        processed += 1;
    }
    let next = if base_pos < base.items.len()
        || target_pos < targets.items.len()
        || base.next.is_some()
        || targets.next.is_some()
    {
        last_suffix.map(|suffix| {
            let mut key = base_prefix;
            key.extend_from_slice(&suffix);
            key
        })
    } else {
        None
    };
    Ok(Page { items, next })
}

pub(super) async fn resolve_path_at(
    tr: &Transaction,
    namespace: Uuid,
    components: Vec<&[u8]>,
    snapshot: bool,
) -> Result<Option<ResolvedPath>> {
    resolve_path_at_mode(tr, namespace, components, snapshot, true).await
}

pub(super) async fn resolve_path_at_mode(
    tr: &Transaction,
    namespace: Uuid,
    components: Vec<&[u8]>,
    snapshot: bool,
    _load_attributes: bool,
) -> Result<Option<ResolvedPath>> {
    resolve_path_with_scan_at(tr, namespace, components, snapshot, None).await
}

async fn resolve_path_with_scan_at(
    tr: &Transaction,
    namespace: Uuid,
    components: Vec<&[u8]>,
    snapshot: bool,
    queued: Option<&QueuedVolumeScan<'_>>,
) -> Result<Option<ResolvedPath>> {
    require_namespace_readable(tr, namespace).await?;
    if tr
        .get(&control::managed_key(namespace), snapshot)
        .await?
        .as_deref()
        != Some(&[][..])
    {
        return Err(CatalogError::Invalid("路径查询要求受管命名空间"));
    }
    let root = tr
        .get(&node_key(namespace, Uuid::nil()), snapshot)
        .await?
        .ok_or(CatalogError::Corrupt("命名空间根节点缺失"))?;
    let mut node = decode_node(&root)?;
    if node.kind != NodeKind::Directory || !node.parent.is_nil() || !node.name.is_empty() {
        return Err(CatalogError::Corrupt("命名空间根节点损坏"));
    }
    let mut id = Uuid::nil();
    for component in components {
        if node.kind != NodeKind::Directory {
            return Err(CatalogError::Invalid("路径中间分量不是目录"));
        }
        let Some((child_id, child_node)) =
            path_child_at(tr, namespace, id, component, snapshot).await?
        else {
            return Ok(None);
        };
        id = child_id;
        node = child_node;
    }
    resolve_node_at(tr, namespace, id, node, snapshot, queued).await
}

async fn path_child_at(
    tr: &Transaction,
    namespace: Uuid,
    parent: Uuid,
    name: &[u8],
    snapshot: bool,
) -> Result<Option<(Uuid, Node)>> {
    let Some(child) = tr
        .get(&child_key(namespace, parent, name), snapshot)
        .await?
    else {
        if requests::prefix_has_rows(tr, &unavailable_volume_prefix(namespace)).await? {
            return Err(CatalogError::Incomplete);
        }
        return Ok(None);
    };
    let child_id = uuid_from(&child)?;
    if child_id.is_nil() {
        return Err(CatalogError::Corrupt("目录项指向根节点"));
    }
    let raw = tr
        .get(&node_key(namespace, child_id), snapshot)
        .await?
        .ok_or(CatalogError::Corrupt("目录项指向缺失 inode"))?;
    let child_node = decode_node(&raw)?;
    if child_node.parent != parent || child_node.name != name {
        return Err(CatalogError::Corrupt("目录项与 inode 不一致"));
    }
    Ok(Some((child_id, child_node)))
}

async fn resolve_node_at(
    tr: &Transaction,
    namespace: Uuid,
    id: Uuid,
    node: Node,
    snapshot: bool,
    queued: Option<&QueuedVolumeScan<'_>>,
) -> Result<Option<ResolvedPath>> {
    if node.kind == NodeKind::Directory {
        if tr.get(&head_key(namespace, id), snapshot).await?.is_some() {
            return Err(CatalogError::Corrupt("目录存在文件 head"));
        }
        return Ok(Some(ResolvedPath::Directory {
            id,
            version: node
                .directory_version
                .ok_or(CatalogError::Corrupt("目录属性版本缺失"))?,
            attributes: node.attributes,
        }));
    }
    let head = tr
        .get(&head_key(namespace, id), snapshot)
        .await?
        .ok_or(CatalogError::Corrupt("文件 head 缺失"))?;
    let head = decode_head(&head)?;
    let copy = tr
        .get(&copy_key(namespace, id, head.copy_id), snapshot)
        .await?
        .ok_or(CatalogError::Corrupt("当前物理副本缺失"))?;
    let copy = match decode_stored_copy(&copy)? {
        StoredCopy::Present(copy) => copy,
        StoredCopy::Reclaimed { .. } => {
            return Err(CatalogError::Corrupt("当前物理副本已被回收"));
        }
    };
    if copy.version != head.version || copy.size != head.size {
        return Err(CatalogError::Corrupt(
            "文件 head 与物理副本版本或长度不一致",
        ));
    }
    #[cfg(feature = "fdb")]
    let placement = if matches!(copy.origin, CopyOrigin::DeferredBody { .. }) {
        match deferred_serving_source_with_scan_at(tr, namespace, id, head.copy_id, &copy, queued)
            .await?
        {
            DeferredServingSource::Canonical((placement, _, _)) => placement,
            DeferredServingSource::LivePaged => return Err(CatalogError::Incomplete),
        }
    } else {
        require_serving_copy_with_scan_at(tr, namespace, &copy, queued).await?
    };
    #[cfg(not(feature = "fdb"))]
    let placement = require_serving_copy_with_scan_at(tr, namespace, &copy, queued).await?;
    let scan = VolumeScan {
        generation: copy.volume_generation,
        id: copy.volume_scan_id,
    };
    let reverse = tr
        .get(
            &volume_key(copy.volume_id, scan.id, namespace, id, head.copy_id),
            snapshot,
        )
        .await?
        .ok_or(CatalogError::Corrupt("当前副本缺少卷反向索引"))?;
    if reverse.len() != 40 || read_u64(&reverse) != head.version {
        return Err(CatalogError::Corrupt("当前副本卷反向索引损坏"));
    }
    Ok(Some(ResolvedPath::File {
        id,
        head,
        copy: Box::new(copy),
        placement,
        object_metadata: object_metadata::read_at(
            tr,
            namespace,
            node.attributes.as_ref().map(NodeAttributes::digest),
        )
        .await?,
        attributes: node.attributes,
    }))
}

// A source may also be an immutable, owner-fenced maintenance checkpoint.
// Selection and byte reading still prove the current label/head and PR fence.
pub(super) async fn read_source_at(
    tr: &Transaction,
    serial: &str,
    path: &[u8],
    resolved: ResolvedPath,
) -> Result<ActiveReadSource> {
    read_source_core_at(tr, serial, path, resolved, None, None).await
}
pub(super) async fn read_retained_source_at(
    tr: &Transaction,
    serial: &str,
    path: &[u8],
    resolved: ResolvedPath,
    authority: RetainedLedgerAuthority,
) -> Result<ActiveReadSource> {
    authority.require_at(tr, authority.owner()).await?;
    read_source_core_at(tr, serial, path, resolved, Some(authority), None).await
}
async fn read_source_core_at(
    tr: &Transaction,
    serial: &str,
    path: &[u8],
    resolved: ResolvedPath,
    ledger: Option<RetainedLedgerAuthority>,
    queued: Option<&QueuedVolumeScan<'_>>,
) -> Result<ActiveReadSource> {
    let ResolvedPath::File {
        id,
        ref head,
        ref copy,
        ref placement,
        ..
    } = resolved
    else {
        return Err(CatalogError::Invalid("目录不能作为普通文件读取"));
    };
    if placement.library_serial != serial || copy.media.as_ref().is_some_and(|m| m.native_symlink) {
        return Err(CatalogError::Invalid("读取来源带库不符或为原生符号链接"));
    }
    #[cfg(feature = "fdb")]
    if matches!(copy.origin, CopyOrigin::DeferredBody { .. }) {
        if let Some(authority) = ledger {
            let original = authority.deferred().ok_or(CatalogError::Incomplete)?;
            if !authority.matches_selection(placement.namespace, id, head, copy)
                || original.placement != *placement
            {
                return Err(CatalogError::Corrupt("延迟正文保留读取与原 child 选择不同"));
            }
            return Ok(ActiveReadSource {
                resolved,
                path: path.to_vec(),
                layout: Some(original.binding.clone()),
                marker_upgrade: false,
                snapshot: None,
                source: original.source,
                baseline: original.baseline.clone(),
                location: body_layouts::BindingLocation::RetainedDeferred(authority.clone()),
                ledger: Some(authority),
            });
        }
        let source = deferred_serving_source_with_scan_at(
            tr,
            placement.namespace,
            id,
            head.copy_id,
            copy,
            queued,
        )
        .await?;
        let (actual_placement, deferred, baseline) = match source {
            DeferredServingSource::Canonical(source) => source,
            DeferredServingSource::LivePaged => {
                if let Some(reference) = reservation::directory_overlay::typed::file_reference_at(
                    tr,
                    placement.namespace,
                    id,
                )
                .await?
                {
                    let member =
                        reservation::directory_overlay::typed::read_member_at(tr, reference)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                    if member.metadata != resolved {
                        return Err(CatalogError::Corrupt("分页正文读取与原选择不同"));
                    }
                    let source = member.source_index();
                    return Ok(ActiveReadSource {
                        resolved,
                        path: path.to_vec(),
                        layout: Some(member.binding),
                        marker_upgrade: false,
                        snapshot: None,
                        location: body_layouts::BindingLocation::Paged(reference),
                        ledger: None,
                        source,
                        baseline: member.baseline,
                    });
                }
                return Err(CatalogError::Incomplete);
            }
        };
        let binding = body_layouts::binding_at(tr, placement.namespace, id, head.copy_id)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let raw = tr
            .get(&copy_key(placement.namespace, id, head.copy_id), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if actual_placement != *placement
            || decode_copy(&raw)? != **copy
            || !body_layouts::has_required_copy_at(tr, placement.namespace, id, head.copy_id)
                .await?
            || !binding.matches_copy(
                placement.namespace,
                id,
                head.copy_id,
                copy,
                deferred.baseline,
            )
            || !binding.matches_deferred(&deferred)?
        {
            return Err(CatalogError::Corrupt("延迟正文发布副本或必需布局不同"));
        }
        return Ok(ActiveReadSource {
            resolved,
            path: path.to_vec(),
            layout: Some(binding),
            marker_upgrade: false,
            snapshot: None,
            location: body_layouts::BindingLocation::Ordinary,
            ledger: None,
            source: deferred.baseline,
            baseline,
        });
    }
    let (baseline, _) = ready_scan_for_copy_at(tr, copy, queued).await?;
    if copy.volume_scan_id != baseline.id || copy.volume_generation < baseline.generation {
        return Err(CatalogError::Corrupt("活动文件副本与导入基线不一致"));
    }
    let (source, mut baseline_source) = if copy.volume_generation == baseline.generation {
        let identity = index_evidence::require_identity(tr, copy.volume_id, baseline).await?;
        (identity.head().into(), Some(identity))
    } else {
        let index = active_volume::observed_copy_index_at(
            tr,
            serial,
            copy.volume_id,
            copy.volume_generation,
        )
        .await?
        .ok_or(CatalogError::Corrupt("活动文件副本缺少已观察索引"))?;
        (index, None)
    };

    let original_baseline = baseline_source.clone();
    let layout = async {
        let (global, required) =
            body_layouts::binding_with_requirement_at(tr, placement.namespace, id, head.copy_id)
                .await?;
        let marker_upgrade = global.is_some() && !required;
        if global.is_none() || marker_upgrade {
            if let Some((locator, receipt, _)) =
                published_file_receipt_at(tr, placement.namespace, id).await?
            {
                if receipt.copy_id == head.copy_id {
                    active_batch::require_declared_layout_at(tr, locator, &receipt, source).await?;
                }
            }
        }
        Ok::<_, CatalogError>((global, marker_upgrade))
    };
    let ((global, marker_upgrade), raw_copy) = tokio::try_join!(layout, async {
        // The layout and publication checks take precedence over a copy read error.
        Ok(tr
            .get(&copy_key(placement.namespace, id, head.copy_id), false)
            .await)
    })?;
    let raw_copy = raw_copy?;
    if let Some(authority) = &ledger {
        if !authority.matches_selection(placement.namespace, id, head, copy) {
            return Err(CatalogError::Corrupt("保留读取与原 child 选择不同"));
        }
    } else if raw_copy
        .as_deref()
        .map(decode_stored_copy)
        .transpose()?
        .is_some_and(|copy| matches!(copy, StoredCopy::Reclaimed { .. }))
    {
        return Err(CatalogError::Invalid("退休副本读取缺少原保留账本授权"));
    }
    let (layout, scoped) = if global.is_none() {
        match &ledger {
            Some(authority) => (
                body_layouts::retained_binding_at(tr, authority).await?,
                true,
            ),
            None => (None, false),
        }
    } else {
        (global, false)
    };
    let original_raw = ledger
        .as_ref()
        .map(RetainedLedgerAuthority::original_record)
        .or(raw_copy.as_deref());
    if let Some(binding) = &layout {
        if !binding.matches_copy(placement.namespace, id, head.copy_id, copy, source)
            || !binding.matches_raw_copy(original_raw)
        {
            return Err(CatalogError::Corrupt("正文布局绑定与原读取副本不同"));
        }
        if let Some(identity) = binding.source_identity() {
            if baseline_source
                .as_ref()
                .is_some_and(|original| original != identity)
            {
                return Err(CatalogError::Corrupt("LB2 来源链与原导入基线不同"));
            }
            baseline_source = Some(identity.clone());
        }
    }
    let snapshot = if let Some(authority) = &ledger {
        Some(
            body_layouts::CopyReadSnapshot::capture_retained_at(
                tr,
                serial,
                &resolved,
                source,
                original_baseline,
                baseline,
                authority.clone(),
            )
            .await?,
        )
    } else if layout.is_none() || marker_upgrade {
        body_layouts::CopyReadSnapshot::capture_at(
            tr,
            serial,
            &resolved,
            source,
            original_baseline,
            baseline,
        )
        .await?
    } else {
        None
    };
    let location = if let Some(authority) = &ledger {
        body_layouts::BindingLocation::Retained {
            snapshot: snapshot.as_ref().ok_or(CatalogError::Incomplete)?.clone(),
            authority: authority.clone(),
            scoped,
        }
    } else {
        body_layouts::BindingLocation::Ordinary
    };

    Ok(ActiveReadSource {
        resolved,
        layout,
        marker_upgrade,
        snapshot,
        location,
        ledger,
        path: path.to_vec(),
        source,
        baseline: baseline_source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_read_uses_original_uid_when_the_logical_name_has_changed() {
        use crate::catalog::volume_extents::ExpectedIndex;
        use crate::ltfs::index::{Extent, FileNode, IndexLocation, LtfsIndex};
        use sha2::{Digest, Sha256};
        let volume = Uuid::new_v4();
        let namespace = Uuid::new_v4();
        let pool = Uuid::new_v4();
        let mut index = LtfsIndex::empty(volume, "rename read fixture".into(), 'b');
        index.generation = 2;
        index.self_location = IndexLocation {
            partition: 'b',
            start_block: 30,
        };
        index.previous_location = Some(IndexLocation {
            partition: 'b',
            start_block: 5,
        });
        index.highest_file_uid = 4;
        index.root.files.push(FileNode {
            name: "old-name".into(),
            meta: crate::ltfs::index::NodeMeta {
                file_uid: 2,
                ..index.root.meta.clone()
            },
            length: 3,
            xattrs: vec![crate::ltfs::index::Xattr {
                key: "ltfs.hash.sha256sum".into(),
                value: format!("{:x}", Sha256::digest(b"abc")),
                base64: false,
            }],
            extents: vec![Extent {
                partition: 'b',
                start_block: 20,
                byte_offset: 0,
                byte_count: 3,
                file_offset: 0,
            }],
            ..Default::default()
        });
        index.root.files.push(FileNode {
            name: "link".into(),
            meta: crate::ltfs::index::NodeMeta {
                file_uid: 3,
                ..index.root.meta.clone()
            },
            symlink: Some("old-name".into()),
            ..Default::default()
        });
        index.root.files.push(FileNode {
            name: "new-name".into(),
            meta: crate::ltfs::index::NodeMeta {
                file_uid: 4,
                ..index.root.meta.clone()
            },
            length: 3,
            extents: vec![Extent {
                partition: 'b',
                start_block: 21,
                byte_offset: 0,
                byte_count: 3,
                file_offset: 0,
            }],
            ..Default::default()
        });
        let xml = index.to_xml().unwrap();
        let expected = ExpectedIndex {
            volume_uuid: volume,
            generation: index.generation,
            location: index.self_location,
            sha256: Sha256::digest(&xml).into(),
        };
        let root = std::env::temp_dir().join(format!("rename-data-uid-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        eprintln!("rename_data_uid_workspace={}", root.display());
        let path = root.join("original.db");
        VolumeExtentCache::build(&xml[..], &path, expected).unwrap();
        let cache = VolumeExtentCache::open(&path, expected).unwrap();
        let copy = PhysicalCopy {
            version: 1,
            origin: CopyOrigin::FileRequest { request_epoch: 1 },
            volume_id: volume,
            volume_generation: index.generation,
            volume_scan_id: Uuid::new_v4(),
            ltfs_file_uid: 2,
            size: 3,
            content_digest: ContentDigest::Sha256(Sha256::digest(b"abc").into()),
            media: None,
        };
        let resolved = ResolvedPath::File {
            id: Uuid::new_v4(),
            head: FileHead {
                version: 1,
                size: 3,
                copy_id: Uuid::new_v4(),
            },
            copy: Box::new(copy),
            placement: VolumePlacement {
                volume_id: volume,
                namespace,
                pool_id: pool,
                library_serial: "RENAME".into(),
                barcode: "REN001L8".into(),
            },
            attributes: None,
            object_metadata: None,
        };
        let original = format!("/{pool}/old-name");
        assert!(plan_read(resolved.clone(), original.as_bytes(), &cache).is_ok());
        let moved = format!("/{pool}/new-name");
        let read = plan_read(resolved.clone(), moved.as_bytes(), &cache)
            .expect("a new logical name must still read the fixed original data UID");
        assert_eq!(read.physical.path, "old-name");
        assert_eq!(
            plan_read(
                resolved.clone(),
                format!("/{pool}/absent-name").as_bytes(),
                &cache
            )
            .unwrap()
            .physical
            .path,
            "old-name"
        );
        assert_eq!(read.physical.length, 3);
        let mut alias = resolved.clone();
        let ResolvedPath::File { copy, .. } = &mut alias else {
            unreachable!()
        };
        copy.ltfs_file_uid = 3;
        copy.size = 0;
        assert!(plan_read(alias, moved.as_bytes(), &cache).is_err());
        let mut wrong = resolved.clone();
        let ResolvedPath::File { copy, .. } = &mut wrong else {
            unreachable!()
        };
        copy.ltfs_file_uid = 999;
        assert!(matches!(
            plan_read(wrong, moved.as_bytes(), &cache),
            Err(CatalogError::Corrupt(_))
        ));
        let mut wrong = resolved.clone();
        let ResolvedPath::File { copy, .. } = &mut wrong else {
            unreachable!()
        };
        copy.size = 4;
        assert!(plan_read(wrong, moved.as_bytes(), &cache).is_err());
        assert!(
            plan_read(
                resolved.clone(),
                format!("/{}/new-name", Uuid::new_v4()).as_bytes(),
                &cache
            )
            .is_err()
        );
        let mut ee = resolved.clone();
        let ResolvedPath::File { copy, .. } = &mut ee else {
            unreachable!()
        };
        copy.media = Some(crate::managed_catalog::MediaProvenance {
            version: (1, 0),
            logical_file_uid: 3,
            physical_path: "old-name".into(),
            ee_alias: true,
            native_symlink: false,
        });
        assert!(plan_read(ee.clone(), moved.as_bytes(), &cache).is_ok());
        let mut changed = ee.clone();
        let ResolvedPath::File { copy, .. } = &mut changed else {
            unreachable!()
        };
        copy.ltfs_file_uid = 4;
        assert!(matches!(
            plan_read(changed, moved.as_bytes(), &cache),
            Err(CatalogError::Corrupt(_))
        ));
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("DELETE FROM extents WHERE uid='2'; DELETE FROM files WHERE uid='2'")
            .unwrap();
        assert!(matches!(
            plan_read(ee.clone(), moved.as_bytes(), &cache),
            Err(CatalogError::Corrupt(_))
        ));
        // Simulate an unreadable index in this test's private SQLite cache.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("ALTER TABLE files RENAME TO missing_files")
            .unwrap();
        assert!(matches!(
            plan_read(resolved, moved.as_bytes(), &cache),
            Err(CatalogError::Cache(_))
        ));
        assert!(matches!(
            plan_read(ee, moved.as_bytes(), &cache),
            Err(CatalogError::Cache(_))
        ));
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn path_validation_rejects_ambiguous_or_unbounded_paths() {
        assert!(path_components(b"/").unwrap().is_empty());
        assert_eq!(
            path_components(b"/a/b").unwrap(),
            vec![&b"a"[..], &b"b"[..]]
        );
        for path in [
            &b""[..],
            &b"a"[..],
            &b"/a//b"[..],
            &b"/a/"[..],
            &b"/./a"[..],
            &b"/../a"[..],
            &b"/a\0b"[..],
        ] {
            assert!(path_components(path).is_err());
        }
        let deep = format!("/{}", "a/".repeat(usize::from(MAX_DEPTH)));
        assert!(path_components(deep.as_bytes()).is_err());
    }
}

#[cfg(all(test, feature = "fdb"))]
impl ManagedCatalog {
    pub(super) async fn fixture_projected_metadata_at(
        tr: &Transaction,
        namespace: Uuid,
        serial: &str,
        path: &[u8],
    ) -> Result<Option<ResolvedPath>> {
        Self::active_metadata_at(tr, namespace, serial, path_components(path)?).await
    }

    pub(super) async fn fixture_projected_source_at(
        tr: &Transaction,
        namespace: Uuid,
        serial: &str,
        path: &[u8],
        fence: ReadCatalogFence<'_>,
    ) -> Result<Option<ActiveReadSource>> {
        Self::active_read_source_at(
            tr,
            namespace,
            serial,
            path,
            path_components(path)?,
            Some(fence),
        )
        .await
    }

    pub(in crate::managed_catalog) async fn fixture_directory_overlay_snapshot(
        &self,
        leader: &physical::ActiveFileIntent,
        intents: &[physical::ActiveFileIntent],
        paths: &[Vec<u8>],
        root: &[u8],
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
        read_version: Option<i64>,
    ) -> Result<(i64, [usize; 4])> {
        let started = std::time::Instant::now();
        let (result, validations) = reservation::directory_overlay::measure_snapshot(
            self.fixture_directory_overlay_snapshot_inner(
                leader,
                intents,
                paths,
                root,
                route,
                owner,
                read_version,
            ),
        )
        .await;
        let result = result?;
        if result.1[3] != 0 && intents.len() == 17 {
            assert_eq!(
                validations,
                [1, 17],
                "single group validation for all 17 results"
            );
            eprintln!(
                "paged snapshot: version={} pinned={} elapsed_ms={} group_loads={} member_validations={}",
                result.0,
                read_version.is_some(),
                started.elapsed().as_millis(),
                validations[0],
                validations[1]
            );
        }
        Ok(result)
    }

    async fn fixture_directory_overlay_snapshot_inner(
        &self,
        leader: &physical::ActiveFileIntent,
        intents: &[physical::ActiveFileIntent],
        paths: &[Vec<u8>],
        root: &[u8],
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
        read_version: Option<i64>,
    ) -> Result<(i64, [usize; 4])> {
        let mut tr = self.db.create_trx()?;
        if let Some(version) = read_version {
            tr.set_read_version(version);
        }
        let version = tr.get_read_version().await?;
        let serial = &leader.library_serial;
        let fence = ReadCatalogFence::Drive(owner);
        let namespace = fence.namespace(&tr, serial, route).await?;
        if namespace != leader.namespace || intents.len() != paths.len() {
            return Err(CatalogError::Invalid("实验分页目录读范围不同"));
        }
        let projection = reservation::directory_overlay::project_at(&mut tr, leader).await?;
        let mut counts = [0; 4];
        {
            use futures_util::{StreamExt, stream};
            let projection = &projection;
            // Every result rechecks its exact request and receipt using the
            // full group proof already authenticated in this transaction.
            let mut pending = stream::iter(intents.iter().zip(paths))
                .map(|(intent, path)| async move {
                    let request = intent.request();
                    let (metadata, source, (result, _)) = tokio::try_join!(
                        projection.metadata(namespace, serial, path),
                        projection.source(namespace, serial, path, fence),
                        projection.result(&request, route),
                    )?;
                    if let Some(ref metadata) = metadata {
                        if !matches!(metadata, ResolvedPath::File { id, head, copy, .. } if *id == intent.file_id && head.version == 1 && head.size == intent.expected_size && copy.content_digest == intent.expected_digest) {
                            return Err(CatalogError::Corrupt("实验分页目录 HEAD 版本不同"));
                        }
                    }
                    if let Some(ref source) = source {
                        let metadata = source.metadata();
                        if metadata.id != intent.file_id || metadata.head.version != 1
                            || metadata.head.size != intent.expected_size
                            || metadata.copy.content_digest != intent.expected_digest {
                            return Err(CatalogError::Corrupt("实验分页目录 GET 版本不同"));
                        }
                    }
                    let terminal = match result {
                        Some(PublishOutcome::AlreadyApplied(1)) => 1,
                        None => 0,
                        _ => return Err(CatalogError::Corrupt("实验分页目录原结果不同")),
                    };
                    Ok::<_, CatalogError>((usize::from(metadata.is_some()), usize::from(source.is_some()), terminal))
                })
                .buffer_unordered(8);
            while let Some(result) = pending.next().await {
                let (head, get, terminal) = result?;
                counts[0] += head;
                counts[1] += get;
                counts[3] += terminal;
            }
        }
        let visible = projection.children(namespace, root).await?;
        counts[2] = visible
            .items
            .iter()
            .filter(|child| intents.iter().any(|intent| child.name == intent.name))
            .count();
        // Deliberately drop the RYW projection transaction, never commit it.
        drop(projection);
        drop(tr);
        Ok((version, counts))
    }
}
