//! Immutable, owner-fenced payload storage for node plans. Stored bytes are
//! inert: a sealed object is neither a mutation admission nor an S4 proof.
use super::control::{fs_node_tasks, node_attempts};
use super::*;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodePlanObject {
    library: String,
    namespace: Uuid,
    digest: [u8; 32],
    len: u32,
}
impl NodePlanObject {
    pub fn new(
        library: &str,
        namespace: Uuid,
        digest: [u8; 32],
        len: u32,
        max_bytes: usize,
    ) -> Result<Self> {
        control::validate_physical_serial(library)?;
        if namespace.is_nil()
            || len == 0
            || len as usize > MAX_REPRESENTABLE
            || len as usize > max_bytes
        {
            return Err(CatalogError::Invalid("节点计划对象身份、长度或预算无效"));
        }
        Ok(Self {
            library: library.into(),
            namespace,
            digest,
            len,
        })
    }
    pub fn for_bytes(
        library: &str,
        namespace: Uuid,
        bytes: &[u8],
        max_bytes: usize,
    ) -> Result<Self> {
        let len =
            u32::try_from(bytes.len()).map_err(|_| CatalogError::Invalid("节点计划对象过长"))?;
        let mut reference = Self::new(library, namespace, [0; 32], len, max_bytes)?;
        reference.digest = Sha256::new()
            .chain_update(super::node_mutation::DOMAIN)
            .chain_update(bytes)
            .finalize()
            .into();
        Ok(reference)
    }
    pub fn library(&self) -> &str {
        &self.library
    }
    pub fn namespace(&self) -> Uuid {
        self.namespace
    }
    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }
    pub fn byte_len(&self) -> u32 {
        self.len
    }
    pub fn chunks(&self) -> u16 {
        (self.len as usize)
            .div_ceil(CHUNK_SIZE)
            .try_into()
            .expect("validated length")
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut out = b"J\x01".to_vec();
        out.extend_from_slice(&(self.library.len() as u16).to_be_bytes());
        out.extend_from_slice(self.library.as_bytes());
        out.extend_from_slice(self.namespace.as_bytes());
        out.extend_from_slice(&self.digest);
        out.extend_from_slice(&self.len.to_be_bytes());
        out
    }
    pub fn decode(raw: &[u8]) -> Result<Self> {
        if raw.len() < 56 || &raw[..2] != b"J\x01" {
            return Err(CatalogError::Corrupt("节点计划对象引用版本或长度"));
        }
        let len = u16::from_be_bytes(raw[2..4].try_into().expect("length checked")) as usize;
        if raw.len() != 56 + len {
            return Err(CatalogError::Corrupt("节点计划对象带库字段长度"));
        }
        let library = std::str::from_utf8(&raw[4..4 + len])
            .map_err(|_| CatalogError::Corrupt("节点计划对象带库编码"))?;
        Self::new(
            library,
            uuid_from(&raw[4 + len..20 + len])?,
            raw[20 + len..52 + len].try_into().expect("length checked"),
            u32::from_be_bytes(raw[52 + len..56 + len].try_into().expect("length checked")),
            MAX_REPRESENTABLE,
        )
        .map_err(|_| CatalogError::Corrupt("节点计划对象引用字段"))
    }
    fn prefix(&self) -> Vec<u8> {
        // @ is already included in namespace-owned cleanup. b is reserved for
        // these inert objects, separate from management tasks and media gates.
        let mut out = key(b'@');
        out.extend_from_slice(self.namespace.as_bytes());
        out.push(b'b');
        out.extend_from_slice(&(self.library.len() as u16).to_be_bytes());
        out.extend_from_slice(self.library.as_bytes());
        out.extend_from_slice(&self.digest);
        out.extend_from_slice(&self.len.to_be_bytes());
        out
    }
    fn marker(&self) -> Vec<u8> {
        let mut key = self.prefix();
        key.push(0);
        key
    }
    fn chunk(&self, index: u16) -> Vec<u8> {
        let mut key = self.prefix();
        key.push(1);
        key.extend_from_slice(&index.to_be_bytes());
        key
    }
    fn chunk_len(&self, index: u16) -> usize {
        CHUNK_SIZE.min(self.len as usize - usize::from(index) * CHUNK_SIZE)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Progress {
    token: Uuid,
    sealed: bool,
    next: u16,
}
impl Progress {
    fn encode(self) -> [u8; 20] {
        let mut out = [0; 20];
        out[0] = 1;
        out[1..17].copy_from_slice(self.token.as_bytes());
        out[17] = u8::from(self.sealed);
        out[18..20].copy_from_slice(&self.next.to_be_bytes());
        out
    }
    fn decode(raw: &[u8], object: &NodePlanObject) -> Result<Self> {
        if raw.len() != 20 || raw[0] != 1 || raw[17] > 1 {
            return Err(CatalogError::Corrupt("节点计划对象上传标记"));
        }
        let value = Self {
            token: uuid_from(&raw[1..17])?,
            sealed: raw[17] == 1,
            next: u16::from_be_bytes(raw[18..20].try_into().expect("length checked")),
        };
        if value.token.is_nil()
            || value.next > object.chunks()
            || (value.sealed && value.next != object.chunks())
        {
            return Err(CatalogError::Corrupt("节点计划对象上传进度"));
        }
        Ok(value)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodePlanUpload {
    Sealed,
    AlreadySealed,
}

async fn live(
    tr: &Transaction,
    object: &NodePlanObject,
    route: ActiveLibraryRoute,
    owner: u64,
) -> Result<()> {
    if route.route.namespace != object.namespace {
        return Err(CatalogError::Invalid("节点计划对象与当前命名空间不符"));
    }
    fs_node_tasks::metadata_namespace(tr, &object.library, route, owner).await?;
    Ok(())
}
async fn progress_at(tr: &Transaction, object: &NodePlanObject) -> Result<Progress> {
    Progress::decode(
        &tr.get(&object.marker(), false)
            .await?
            .ok_or(CatalogError::Incomplete)?,
        object,
    )
}
/// The caller must check route/owner and object scope in the same transaction.
/// A sealed payload is still inert; this check grants no admission authority.
pub(super) async fn require_sealed_at(tr: &Transaction, object: &NodePlanObject) -> Result<()> {
    if !progress_at(tr, object).await?.sealed {
        return Err(CatalogError::Incomplete);
    }
    Ok(())
}
fn same_attempt(saved: Progress, initial: Progress) -> Result<()> {
    if saved.token != initial.token {
        return Err(CatalogError::Invalid("节点计划上传已重置，请重试同一对象"));
    }
    Ok(())
}

async fn require_upload_state(
    tr: &Transaction,
    original_state: Option<(&[u8], &[u8])>,
) -> Result<()> {
    if let Some((key, expected)) = original_state
        && tr.get(key, false).await?.as_deref() != Some(expected)
    {
        return Err(CatalogError::Corrupt("节点计划已关联但原对象未封口"));
    }
    Ok(())
}

fn io(phase: &'static str, source: std::io::Error) -> CatalogError {
    CatalogError::NodePlanIo { phase, source }
}

impl ManagedCatalog {
    /// Store a validated plan for its current owner. This only persists inert
    /// payload bytes; callers still need durable admission before any media IO.
    pub async fn upload_node_mutation_plan(
        &self,
        route: ActiveLibraryRoute,
        owner: u64,
        plan: &NodeMutationPlan,
        max_bytes: usize,
    ) -> Result<NodePlanObject> {
        if plan.context().owner_epoch != owner {
            return Err(CatalogError::OwnerFenced);
        }
        let c = plan.context();
        node_attempts::media_namespace(
            &self.db.create_trx()?,
            &c.library_serial,
            route,
            owner,
            c.previous.volume_uuid,
        )
        .await?;
        let bytes = plan.encode()?;
        let object = NodePlanObject::for_bytes(
            &plan.context().library_serial,
            plan.context().namespace,
            &bytes,
            max_bytes,
        )?;
        self.upload_node_plan_object(
            route,
            node_attempts::metadata_epoch(route, owner),
            &object,
            &mut bytes.as_slice(),
        )
        .await?;
        Ok(object)
    }

    /// Decode the complete sealed payload and bind its semantic identity to
    /// the object reference. A successor may read the original owner's plan;
    /// revalidation and admission remain the responsibility of the ledger.
    pub async fn load_node_mutation_plan(
        &self,
        route: ActiveLibraryRoute,
        owner: u64,
        object: &NodePlanObject,
        max_bytes: usize,
    ) -> Result<NodeMutationPlan> {
        let mut bytes = Vec::new();
        self.node_plan_object_to(route, owner, object, max_bytes, &mut bytes)
            .await?;
        let plan = NodeMutationPlan::decode(&bytes)?;
        if plan.context().library_serial != object.library
            || plan.context().namespace != object.namespace
            || plan.fingerprint() != object.digest
        {
            return Err(CatalogError::Corrupt("节点计划内容与对象作用域不符"));
        }
        Ok(plan)
    }

    /// Stream and resume exact immutable chunks; seal only after the declared
    /// length, EOF and domain-separated digest all match. Partial data remains
    /// resumable and cannot be consumed as an admitted node operation.
    pub async fn upload_node_plan_object<R: Read>(
        &self,
        route: ActiveLibraryRoute,
        owner: u64,
        object: &NodePlanObject,
        input: &mut R,
    ) -> Result<NodePlanUpload> {
        self.upload_node_plan_object_with_state(route, owner, object, input, None)
            .await
    }

    /// Creating or resuming an upload can be bound to the original consumer
    /// state. A consumer that already referenced the object may only verify
    /// its existing sealed bytes.
    pub(super) async fn upload_node_plan_object_with_state<R: Read>(
        &self,
        route: ActiveLibraryRoute,
        owner: u64,
        object: &NodePlanObject,
        input: &mut R,
        original_state: Option<(&[u8], &[u8])>,
    ) -> Result<NodePlanUpload> {
        let token = Uuid::new_v4();
        let initial = self
            .db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        live(&tr, object, route, owner).await?;
                        let saved = tr
                            .get(&object.marker(), false)
                            .await?
                            .as_deref()
                            .map(|raw| Progress::decode(raw, object))
                            .transpose()?;
                        if !saved.as_ref().is_some_and(|value| value.sealed) {
                            require_upload_state(&tr, original_state).await?;
                        }
                        if let Some(saved) = saved {
                            return Ok(saved);
                        }
                        let mut chunks = object.prefix();
                        chunks.push(1);
                        if requests::prefix_has_rows(&tr, &chunks).await? {
                            return Err(CatalogError::Corrupt("节点计划分块缺少上传标记"));
                        }
                        let progress = Progress {
                            token,
                            sealed: false,
                            next: 0,
                        };
                        tr.set(&object.marker(), &progress.encode());
                        Ok(progress)
                    }
                    .await,
                )
            })
            .await??;
        let mut hash = Sha256::new();
        hash.update(super::node_mutation::DOMAIN);
        let mut buffer = vec![0; CHUNK_SIZE];
        for index in 0..object.chunks() {
            let chunk = &mut buffer[..object.chunk_len(index)];
            input.read_exact(chunk).map_err(|e| io("读取计划分块", e))?;
            hash.update(&*chunk);
            let chunk: &[u8] = chunk;
            self.db
                .run(|tr, _| async move {
                    requests::retry_result(
                        async {
                            tr.set_option(foundationdb::options::TransactionOption::SizeLimit(
                                256_000,
                            ))?;
                            live(&tr, object, route, owner).await?;
                            let saved = progress_at(&tr, object).await?;
                            same_attempt(saved, initial)?;
                            if original_state.is_some() && initial.sealed && saved != initial {
                                return Err(CatalogError::Corrupt("节点计划对象封口后改变"));
                            }
                            if index < saved.next {
                                if tr.get(&object.chunk(index), false).await?.as_deref()
                                    != Some(chunk)
                                {
                                    return Err(CatalogError::Corrupt("节点计划对象重试分块不符"));
                                }
                            } else if index == saved.next && !saved.sealed {
                                require_upload_state(&tr, original_state).await?;
                                if tr.get(&object.chunk(index), false).await?.is_some() {
                                    return Err(CatalogError::Corrupt("节点计划分块进度不一致"));
                                }
                                tr.set(&object.chunk(index), chunk);
                                tr.set(
                                    &object.marker(),
                                    &Progress {
                                        next: index + 1,
                                        ..saved
                                    }
                                    .encode(),
                                );
                            } else {
                                return Err(CatalogError::Corrupt("节点计划对象上传进度倒退"));
                            }
                            #[cfg(test)]
                            assert!(tr.get_approximate_size().await? < 256_000);
                            Ok(())
                        }
                        .await,
                    )
                })
                .await??;
        }
        let mut extra = [0];
        loop {
            match input.read(&mut extra) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(io("核对计划结束", e)),
                Ok(0) => break,
                Ok(_) => return Err(CatalogError::Invalid("节点计划对象超过声明长度")),
            }
        }
        if <[u8; 32]>::from(hash.finalize()) != object.digest {
            return Err(CatalogError::Corrupt("节点计划对象内容摘要不符"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        live(&tr, object, route, owner).await?;
                        let saved = progress_at(&tr, object).await?;
                        same_attempt(saved, initial)?;
                        if original_state.is_some() && initial.sealed && saved != initial {
                            return Err(CatalogError::Corrupt("节点计划对象封口后改变"));
                        }
                        if saved.next != object.chunks() {
                            return Err(CatalogError::Corrupt("节点计划对象封口前缺少分块"));
                        }
                        if saved.sealed {
                            return Ok(NodePlanUpload::AlreadySealed);
                        }
                        require_upload_state(&tr, original_state).await?;
                        tr.set(
                            &object.marker(),
                            &Progress {
                                sealed: true,
                                ..saved
                            }
                            .encode(),
                        );
                        Ok(NodePlanUpload::Sealed)
                    }
                    .await,
                )
            })
            .await?
    }

    /// Writes only to the caller's private destination. An error may leave a
    /// partial destination; callers must not publish it before this succeeds.
    pub async fn node_plan_object_to<W: Write>(
        &self,
        route: ActiveLibraryRoute,
        owner: u64,
        object: &NodePlanObject,
        max_bytes: usize,
        output: &mut W,
    ) -> Result<()> {
        if object.len as usize > max_bytes {
            return Err(CatalogError::Invalid("节点计划读取超过处理预算"));
        }
        let tr = self.db.create_trx()?;
        live(&tr, object, route, owner).await?;
        let initial = progress_at(&tr, object).await?;
        if !initial.sealed {
            return Err(CatalogError::Incomplete);
        }
        drop(tr);
        let mut hash = Sha256::new();
        hash.update(super::node_mutation::DOMAIN);
        for index in 0..object.chunks() {
            let tr = self.db.create_trx()?;
            live(&tr, object, route, owner).await?;
            let saved = progress_at(&tr, object).await?;
            same_attempt(saved, initial)?;
            if !saved.sealed {
                return Err(CatalogError::Corrupt("节点计划对象封口倒退"));
            }
            let bytes = tr
                .get(&object.chunk(index), false)
                .await?
                .ok_or(CatalogError::Corrupt("已封口节点计划缺少分块"))?;
            if bytes.len() != object.chunk_len(index) {
                return Err(CatalogError::Corrupt("节点计划对象分块长度"));
            }
            hash.update(bytes.as_ref());
            output
                .write_all(bytes.as_ref())
                .map_err(|e| io("写出计划分块", e))?;
        }
        if <[u8; 32]>::from(hash.finalize()) != object.digest {
            return Err(CatalogError::Corrupt("节点计划对象读取摘要不符"));
        }
        let tr = self.db.create_trx()?;
        live(&tr, object, route, owner).await?;
        if progress_at(&tr, object).await? != initial {
            return Err(CatalogError::Corrupt("节点计划对象读取期间被改变"));
        }
        Ok(())
    }

    /// Explicitly discard an unsealed upload. A fresh token prevents old
    /// writers from sealing a replacement attempt; sealed objects are retained.
    pub async fn discard_partial_node_plan_object(
        &self,
        route: ActiveLibraryRoute,
        owner: u64,
        object: &NodePlanObject,
    ) -> Result<bool> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        live(&tr, object, route, owner).await?;
                        let Some(raw) = tr.get(&object.marker(), false).await? else {
                            let prefix = object.prefix();
                            if requests::prefix_has_rows(&tr, &prefix).await? {
                                return Err(CatalogError::Corrupt("节点计划对象缺少上传标记"));
                            }
                            return Ok(false);
                        };
                        if Progress::decode(&raw, object)?.sealed {
                            return Err(CatalogError::Invalid("不能删除已封口的节点计划对象"));
                        }
                        let prefix = object.prefix();
                        tr.clear_range(&prefix, &prefix_end(&prefix));
                        Ok(true)
                    }
                    .await,
                )
            })
            .await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reference_and_progress_are_strict_scoped_and_bounded() {
        let ns = Uuid::new_v4();
        for len in [
            1,
            CHUNK_SIZE as u32,
            CHUNK_SIZE as u32 + 1,
            MAX_REPRESENTABLE as u32,
        ] {
            let object =
                NodePlanObject::new("SERIAL", ns, [7; 32], len, MAX_REPRESENTABLE).unwrap();
            let encoded = object.encode();
            assert_eq!(NodePlanObject::decode(&encoded).unwrap(), object);
            for end in 0..encoded.len() {
                assert!(NodePlanObject::decode(&encoded[..end]).is_err());
            }
            for next in [0, object.chunks()] {
                let progress = Progress {
                    token: Uuid::new_v4(),
                    sealed: false,
                    next,
                };
                assert_eq!(
                    Progress::decode(&progress.encode(), &object).unwrap(),
                    progress
                );
            }
            let mut changed = encoded;
            changed[1] = 2;
            assert!(NodePlanObject::decode(&changed).is_err());
            let invalid = Progress {
                token: Uuid::new_v4(),
                sealed: true,
                next: 0,
            };
            assert!(Progress::decode(&invalid.encode(), &object).is_err());
        }
        assert!(NodePlanObject::new("SERIAL", ns, [7; 32], 0, MAX_REPRESENTABLE).is_err());
        assert!(
            NodePlanObject::new(
                "SERIAL",
                ns,
                [7; 32],
                MAX_REPRESENTABLE as u32 + 1,
                usize::MAX
            )
            .is_err()
        );
        assert!(NodePlanObject::new("SERIAL", ns, [7; 32], 2, 1).is_err());
        let object = NodePlanObject::for_bytes("SERIAL", ns, b"payload", 7).unwrap();
        assert_ne!(
            object.prefix(),
            NodePlanObject::for_bytes("OTHER", ns, b"payload", 7)
                .unwrap()
                .prefix()
        );
        assert_ne!(
            object.prefix(),
            NodePlanObject::for_bytes("SERIAL", Uuid::new_v4(), b"payload", 7)
                .unwrap()
                .prefix()
        );
        assert!(
            object
                .prefix()
                .starts_with(&[key(b'@'), ns.as_bytes().to_vec()].concat())
        );
        assert!(super::super::cleanup::NAMESPACE_ROWS.contains(&b'@'));
    }
}
