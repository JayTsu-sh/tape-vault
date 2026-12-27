//! Verified FDB layouts keep a single extent inline and page larger plans from a sealed file.

use super::*;
use crate::error::{Result as TapeResult, TapeError};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt};

fn catalog_error(error: CatalogError) -> TapeError {
    TapeError::Catalog(error.to_string())
}

/// A fresh capture is transitional provenance, never a claim that this layout
/// has already been attached to the authoritative FDB copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhysicalPlanProvenance {
    FdbLayout,
    FreshCapture,
}

#[derive(Clone)]
enum PlanBacking {
    Inline(Option<Extent>),
    File(Arc<File>),
}

fn decode_extent(bytes: &[u8; EXTENT_BYTES]) -> Extent {
    Extent {
        partition: bytes[0] as char,
        start_block: u64::from_be_bytes(bytes[1..9].try_into().expect("fixed record")),
        byte_offset: u64::from_be_bytes(bytes[9..17].try_into().expect("fixed record")),
        byte_count: u64::from_be_bytes(bytes[17..25].try_into().expect("fixed record")),
        file_offset: u64::from_be_bytes(bytes[25..33].try_into().expect("fixed record")),
    }
}

/// Minted only after every FDB chunk, layout field and the final binding pass.
/// The writable descriptor is closed before this read-only descriptor escapes.
pub struct VerifiedPhysicalPlan {
    binding: Option<CopyLayoutBinding>,
    path: String,
    volume: Uuid,
    uid: u64,
    length: u64,
    block_size: u32,
    partitions: [char; 2],
    extents: u32,
    backing: PlanBacking,
}

impl VerifiedPhysicalPlan {
    #[cfg(test)]
    pub(crate) fn binding(&self) -> &CopyLayoutBinding {
        self.binding.as_ref().expect("FDB layout plan")
    }

    pub(in crate::managed_catalog) fn matches_binding(&self, binding: &CopyLayoutBinding) -> bool {
        self.binding.as_ref() == Some(binding)
    }

    /// This describes provenance only; neither kind grants device access or
    /// replaces the caller's final catalog, owner and physical-head checks.
    pub fn provenance(&self) -> PhysicalPlanProvenance {
        if self.binding.is_some() {
            PhysicalPlanProvenance::FdbLayout
        } else {
            PhysicalPlanProvenance::FreshCapture
        }
    }

    pub(crate) fn matches_extents(&self, expected: &[Extent]) -> TapeResult<bool> {
        let mut actual = self.extents();
        for extent in expected {
            match actual.next().transpose()? {
                Some(value) if &value == extent => {}
                _ => return Ok(false),
            }
        }
        Ok(actual.next().transpose()?.is_none())
    }

    pub(crate) fn from_recorded_capture(
        source: &ActiveReadSource,
        captured: &crate::ltfs::recovery::CapturedIndexSource,
        label: &crate::ltfs::label::LtfsLabel,
        directory: &std::path::Path,
        budget: crate::local_read_storage::ReadStorageBudget,
    ) -> TapeResult<Self> {
        let (path, node) = source.captured_body(captured).map_err(catalog_error)?;
        Self::seal_extent_slice(source, path, &node.extents, label, directory, budget)
    }

    fn seal_extent_slice(
        source: &ActiveReadSource,
        path: String,
        extents: &[Extent],
        label: &crate::ltfs::label::LtfsLabel,
        directory: &std::path::Path,
        budget: crate::local_read_storage::ReadStorageBudget,
    ) -> TapeResult<Self> {
        let copy = source.copy();
        if label.volume_uuid != copy.volume_id {
            return Err(TapeError::Catalog("临时正文计划的实际卷与副本不同".into()));
        }
        let partitions = [label.index_partition, label.data_partition];
        if label.blocksize == 0
            || partitions[0] == partitions[1]
            || !partitions.iter().all(|part| matches!(part, 'a' | 'b'))
        {
            return Err(TapeError::Catalog("临时正文计划的介质几何无效".into()));
        }
        let mut offset = 0;
        for extent in extents {
            validate_layout_extent(extent, label.blocksize, partitions, &mut offset)
                .map_err(catalog_error)?;
        }
        if offset != copy.size {
            return Err(TapeError::Catalog("临时正文计划的长度或几何不同".into()));
        }
        let count = u32::try_from(extents.len()).map_err(|_| TapeError::LocalCapacity {
            reason: "临时正文计划 extent 数超过表示范围".into(),
        })?;
        let bytes = u64::from(count) * EXTENT_BYTES as u64;
        let file = crate::local_read_storage::download_file(
            directory,
            bytes,
            crate::local_read_storage::ReadStorageBudget {
                download_bytes: budget.index_bytes,
                ..budget
            },
        )?;
        let metadata = file.metadata()?;
        let mut output = BufWriter::with_capacity(CHUNK_BYTES, &file);
        for extent in extents {
            output.write_all(&BodyLayout::extent_bytes(extent))?;
        }
        output.flush()?;
        drop(output);
        let readonly = OpenOptions::new()
            .read(true)
            .open(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
        let sealed = readonly.metadata()?;
        if sealed.ino() != metadata.ino()
            || sealed.dev() != metadata.dev()
            || sealed.nlink() != 0
            || sealed.len() != bytes
        {
            return Err(TapeError::Catalog("临时正文计划 inode 或长度改变".into()));
        }
        drop(file);
        Ok(Self {
            binding: None,
            path,
            volume: copy.volume_id,
            uid: copy.ltfs_file_uid,
            length: copy.size,
            block_size: label.blocksize,
            partitions,
            extents: count,
            backing: PlanBacking::File(Arc::new(readonly)),
        })
    }

    pub fn volume(&self) -> Uuid {
        self.volume
    }

    pub fn uid(&self) -> u64 {
        self.uid
    }

    pub fn length(&self) -> u64 {
        self.length
    }

    pub fn block_size(&self) -> u32 {
        self.block_size
    }

    pub fn partitions(&self) -> [char; 2] {
        self.partitions
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn extents(&self) -> PlanExtents {
        PlanExtents {
            backing: self.backing.clone(),
            remaining: self.extents,
            length: u64::from(self.extents) * EXTENT_BYTES as u64,
            file_offset: 0,
            buffer: match self.backing {
                PlanBacking::Inline(_) => Box::new([]),
                PlanBacking::File(_) => vec![0; CHUNK_BYTES].into_boxed_slice(),
            },
            offset: 0,
            filled: 0,
        }
    }
}

/// Independent position-based cursors share only the sealed read-only inode.
/// Cloning a cursor copies one fixed buffer; it never clones all extents.
#[derive(Clone)]
pub struct PlanExtents {
    backing: PlanBacking,
    remaining: u32,
    length: u64,
    file_offset: u64,
    buffer: Box<[u8]>,
    offset: usize,
    filled: usize,
}

impl PlanExtents {
    fn record(&mut self) -> TapeResult<[u8; EXTENT_BYTES]> {
        let PlanBacking::File(file) = &self.backing else {
            unreachable!("inline plan uses its stored extent");
        };
        let mut out = [0; EXTENT_BYTES];
        let mut at = 0;
        while at < out.len() {
            if self.offset == self.filled {
                let count = (self.length - self.file_offset).min(CHUNK_BYTES as u64) as usize;
                if count == 0 {
                    return Err(TapeError::Catalog("正文临时读取计划截断".into()));
                }
                file.read_exact_at(&mut self.buffer[..count], self.file_offset)?;
                self.file_offset += count as u64;
                self.offset = 0;
                self.filled = count;
            }
            let count = (out.len() - at).min(self.filled - self.offset);
            out[at..at + count].copy_from_slice(&self.buffer[self.offset..self.offset + count]);
            self.offset += count;
            at += count;
        }
        Ok(out)
    }
}

impl Iterator for PlanExtents {
    type Item = TapeResult<Extent>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        if let PlanBacking::Inline(extent) = &mut self.backing {
            self.remaining = 0;
            return extent.take().map(Ok);
        }
        match self.record() {
            Ok(bytes) => {
                self.remaining -= 1;
                Some(Ok(decode_extent(&bytes)))
            }
            Err(error) => {
                self.remaining = 0;
                Some(Err(error))
            }
        }
    }
}

async fn require_read_plan_binding_at(
    tr: &Transaction,
    binding: &CopyLayoutBinding,
    location: &BindingLocation,
) -> Result<()> {
    require_namespace(tr, binding.namespace).await?;
    #[cfg(test)]
    if let Some(_member) = location.paged_member_at(tr, binding).await? {
        return Ok(());
    }
    require_complete(tr, binding.storage(), binding.manifest).await?;
    location.require_at(tr).await?;
    if location.selected_binding_at(tr, binding).await?.as_ref() != Some(binding) {
        return Err(CatalogError::Corrupt("正文临时读取计划绑定改变"));
    }
    Ok(())
}

impl ManagedCatalog {
    pub(in crate::managed_catalog) async fn require_read_plan_binding(
        &self,
        binding: &CopyLayoutBinding,
        location: &BindingLocation,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        require_read_plan_binding_at(&tr, binding, location).await
    }

    async fn read_inline_plan_chunk_at(
        &self,
        binding: &CopyLayoutBinding,
        location: &BindingLocation,
    ) -> Result<Vec<u8>> {
        let manifest = binding.manifest;
        let storage = binding.storage();
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        #[cfg(test)]
                        if let Some(member) = location.paged_member_at(&tr, binding).await? {
                            if manifest.chunks != 1 {
                                return Err(CatalogError::Corrupt("分页正文布局不是单分片"));
                            }
                            require_layout_chunk(
                                storage,
                                manifest,
                                0,
                                &chunk_key(storage, manifest, 0),
                                &member.layout_chunk,
                            )?;
                            return Ok(member.layout_chunk);
                        }
                        require_read_plan_binding_at(&tr, binding, location).await?;
                        let prefix = chunk_prefix(storage, manifest);
                        let rows = layout_chunks_at(&tr, &prefix, None, 2).await?;
                        let mut rows = rows.into_iter();
                        let (key, bytes) = rows.next().ok_or(MISSING_LAYOUT_CHUNK)?;
                        require_layout_chunk(storage, manifest, 0, &key, &bytes)?;
                        if rows.next().is_some() {
                            return Err(EXTRA_LAYOUT_CHUNK);
                        }
                        Ok(bytes)
                    }
                    .await,
                )
            })
            .await?
    }

    /// The caller admits this private anonymous file against its disk scratch
    /// budget before calling. Any partial file is consumed and dropped on error.
    pub(crate) async fn prepare_body_read_plan(
        &self,
        binding: &CopyLayoutBinding,
        file: File,
        maximum_bytes: u64,
    ) -> TapeResult<VerifiedPhysicalPlan> {
        self.prepare_body_read_plan_at(binding, &BindingLocation::Ordinary, file, maximum_bytes)
            .await
    }
    pub(in crate::managed_catalog) async fn prepare_inline_body_read_plan_at(
        &self,
        binding: &CopyLayoutBinding,
        location: &BindingLocation,
        maximum_bytes: u64,
    ) -> TapeResult<Option<VerifiedPhysicalPlan>> {
        if binding.manifest.extents > 1 {
            return Ok(None);
        }
        self.prepare_read_plan(binding, location, None, maximum_bytes)
            .await
            .map(Some)
    }

    pub(in crate::managed_catalog) async fn prepare_body_read_plan_at(
        &self,
        binding: &CopyLayoutBinding,
        location: &BindingLocation,
        file: File,
        maximum_bytes: u64,
    ) -> TapeResult<VerifiedPhysicalPlan> {
        self.prepare_read_plan(binding, location, Some(file), maximum_bytes)
            .await
    }

    async fn prepare_read_plan(
        &self,
        binding: &CopyLayoutBinding,
        location: &BindingLocation,
        mut file: Option<File>,
        maximum_bytes: u64,
    ) -> TapeResult<VerifiedPhysicalPlan> {
        binding.validate().map_err(catalog_error)?;
        let path = binding
            .path()
            .strip_prefix('/')
            .ok_or_else(|| TapeError::Catalog("正文布局物理路径缺少卷根".into()))?
            .to_owned();
        let manifest = binding.manifest;
        if u64::from(manifest.len) > maximum_bytes {
            return Err(TapeError::LocalCapacity {
                reason: "FDB 正文布局超过本次临时读取计划磁盘预算".into(),
            });
        }
        let metadata = file.as_ref().map(File::metadata).transpose()?;
        if metadata.as_ref().is_some_and(|metadata| {
            !metadata.is_file()
                || metadata.nlink() != 0
                || metadata.mode() & 0o077 != 0
                || metadata.len() != 0
        }) {
            return Err(TapeError::Catalog(
                "正文读取计划要求空的私有匿名文件".into(),
            ));
        }
        #[cfg(test)]
        let paged = matches!(location, BindingLocation::Paged(_));
        #[cfg(not(test))]
        let paged = false;
        let inline_chunk = if (file.is_none()
            && manifest.chunks == 1
            && matches!(location, BindingLocation::Ordinary))
            || paged
        {
            Some(
                self.read_inline_plan_chunk_at(binding, location)
                    .await
                    .map_err(catalog_error)?,
            )
        } else {
            self.require_read_plan_binding(binding, location)
                .await
                .map_err(catalog_error)?;
            None
        };
        let next = u32::from(inline_chunk.is_some());
        let chunk = inline_chunk.unwrap_or_default();
        let mut hash = Sha256::new();
        hash.update(LAYOUT_DOMAIN);
        hash.update(&chunk);
        let mut reader = LayoutReader {
            catalog: self,
            storage: binding.storage(),
            manifest,
            next,
            chunk,
            offset: 0,
            consumed: 0,
            hash,
            location: Some(location.clone()),
        };
        if reader.fixed::<3>().await.map_err(catalog_error)? != *b"BL1" {
            return Err(TapeError::Catalog("正文布局版本".into()));
        }
        let volume = Uuid::from_bytes(reader.fixed().await.map_err(catalog_error)?);
        let uid = u64::from_be_bytes(reader.fixed().await.map_err(catalog_error)?);
        let length = u64::from_be_bytes(reader.fixed().await.map_err(catalog_error)?);
        let block_size = u32::from_be_bytes(reader.fixed().await.map_err(catalog_error)?);
        let partitions = reader
            .fixed::<2>()
            .await
            .map_err(catalog_error)?
            .map(char::from);
        let extents = u32::from_be_bytes(reader.fixed().await.map_err(catalog_error)?);
        if volume != binding.source.volume_uuid
            || uid != binding.body_uid
            || length != binding.length
            || block_size == 0
            || partitions[0] == partitions[1]
            || !partitions.iter().all(|part| matches!(part, 'a' | 'b'))
            || extents != manifest.extents
        {
            return Err(TapeError::Catalog(
                "正文读取计划头与绑定、几何或清单不一致".into(),
            ));
        }
        let mut expected = 0;
        let mut output = file
            .as_mut()
            .map(|file| BufWriter::with_capacity(CHUNK_BYTES, file));
        let mut inline = None;
        for _ in 0..extents {
            let bytes = reader
                .fixed::<EXTENT_BYTES>()
                .await
                .map_err(catalog_error)?;
            let extent = decode_extent(&bytes);
            validate_layout_extent(&extent, block_size, partitions, &mut expected)
                .map_err(catalog_error)?;
            if let Some(output) = &mut output {
                output.write_all(&bytes)?;
            } else {
                inline = Some(extent);
            }
        }
        if expected != length {
            return Err(TapeError::Catalog("正文读取计划 extent 总长度不符".into()));
        }
        if let Some(output) = &mut output {
            output.flush()?;
        }
        drop(output);
        reader.finish().map_err(catalog_error)?;
        self.require_read_plan_binding(binding, location)
            .await
            .map_err(catalog_error)?;
        let backing = if let Some(file) = file {
            if file.metadata()?.len() != u64::from(extents) * EXTENT_BYTES as u64 {
                return Err(TapeError::Catalog("正文临时读取计划文件长度不符".into()));
            }
            // Drop the only writer after reopening the same unlinked inode read-only.
            let readonly = OpenOptions::new()
                .read(true)
                .open(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
            let reopened = readonly.metadata()?;
            let metadata = metadata.expect("file plan metadata");
            if reopened.dev() != metadata.dev()
                || reopened.ino() != metadata.ino()
                || reopened.nlink() != 0
            {
                return Err(TapeError::Catalog("正文临时读取计划 inode 改变".into()));
            }
            PlanBacking::File(Arc::new(readonly))
        } else {
            PlanBacking::Inline(inline)
        };
        Ok(VerifiedPhysicalPlan {
            binding: Some(binding.clone()),
            path,
            volume,
            uid,
            length,
            block_size,
            partitions,
            extents,
            backing,
        })
    }
}
