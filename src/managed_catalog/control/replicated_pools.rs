//! A multi-library creation has one FDB admission and one publication boundary.
use super::*;
use crate::replicated_pool::{
    CreateReplicatedPool, ReplicatedPoolMember, ResolveReplicatedPoolConflict,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub(in crate::managed_catalog) mod archive;
pub(super) mod files;

const MAX_MEMBERS: usize = 16;
const MAX_TAPES: usize = 100;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Creation {
    input: CreateReplicatedPool,
    published: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    failed: bool,
}

fn domain(kind: u8) -> Vec<u8> {
    let mut out = key(0x84);
    out.extend_from_slice(b"replicated-pools/1/");
    out.push(kind);
    out
}

fn task_key(id: Uuid, kind: u8) -> Vec<u8> {
    let mut out = domain(kind);
    out.extend_from_slice(id.as_bytes());
    out
}

fn name_key(name: &str) -> Vec<u8> {
    let mut key = domain(b'n');
    append_component(&mut key, name.as_bytes());
    key
}

fn ownership_key(ns: Uuid, member: Uuid) -> Vec<u8> {
    let mut out = domain(b'm');
    out.extend_from_slice(ns.as_bytes());
    out.extend_from_slice(member.as_bytes());
    out
}

fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|error| CatalogError::Cache(error.to_string()))
}

fn decode<T: DeserializeOwned>(raw: &[u8]) -> Result<T> {
    serde_json::from_slice(raw).map_err(|_| CatalogError::Corrupt("多副本池记录编码无效"))
}

fn pool_record(input: &CreateReplicatedPool, member: &ReplicatedPoolMember) -> PoolRecord {
    PoolRecord {
        id: member.pool_id,
        name: member.name.clone(),
        library_serial: member.library_serial.clone(),
        created_at_millis: input.created_at_millis,
        file_limit: 200_000,
        policy: PoolPolicy::default(),
        revision: 1,
    }
}

fn validate(input: &CreateReplicatedPool) -> Result<()> {
    if input.version != 1 || input.id.is_nil() || !(2..=MAX_MEMBERS).contains(&input.members.len())
    {
        return Err(CatalogError::Invalid(
            "多副本池须使用非零 UUID 和 2 至 16 个底层池",
        ));
    }
    validate_pool_name(&input.name)?;
    let mut ids = BTreeSet::from([input.id]);
    let mut names = BTreeSet::new();
    let mut tapes = BTreeSet::new();
    for member in &input.members {
        validate_pool(&pool_record(input, member))?;
        if member.namespace.is_nil()
            || member.logical_library.is_some_and(|id| id.is_nil())
            || !ids.insert(member.pool_id)
            || !names.insert((member.namespace, &member.name))
        {
            return Err(CatalogError::Invalid("底层池标识、名称重复或带库范围无效"));
        }
        if member.tapes.is_empty() {
            if member.confirm_format {
                return Err(CatalogError::Invalid("确认初始化须指定磁带"));
            }
        } else {
            logical_libraries::validate_pool_selection(&member.tapes)?;
        }
        for tape in &member.tapes {
            if !tapes.insert(tape) {
                return Err(CatalogError::Invalid("多副本池的底层池不可重复选择条码"));
            }
        }
    }
    if tapes.len() > MAX_TAPES {
        return Err(CatalogError::Invalid("一次多副本池创建最多选择 100 盘磁带"));
    }
    Ok(())
}

async fn read_at(tr: &Transaction, id: Uuid) -> Result<Option<Creation>> {
    let Some(raw) = tr.get(&task_key(id, b'i'), false).await? else {
        return Ok(None);
    };
    let creation: Creation = decode(&raw)?;
    if creation.input.id != id
        || validate(&creation.input).is_err()
        || creation.failed && creation.published
    {
        return Err(CatalogError::Corrupt("多副本池记录与原请求身份不符"));
    }
    Ok(Some(creation))
}

fn release_revision_key(ns: Uuid) -> Vec<u8> {
    let mut key = domain(b'v');
    key.extend_from_slice(ns.as_bytes());
    key
}

fn save_creation(tr: &Transaction, creation: &Creation) -> Result<()> {
    let raw = encode(creation)?;
    let revision = Uuid::new_v4();
    tr.set(&task_key(creation.input.id, b'i'), &raw);
    for member in &creation.input.members {
        tr.set(&release_revision_key(member.namespace), revision.as_bytes());
    }
    Ok(())
}

pub(in crate::managed_catalog::control) async fn release_revision_at(
    tr: &Transaction,
    ns: Uuid,
) -> Result<String> {
    let revision = tr
        .get(&release_revision_key(ns), false)
        .await?
        .as_deref()
        .map(uuid_from)
        .transpose()?
        .unwrap_or(Uuid::nil());
    Ok(format!("{:x}", Sha256::digest(revision.as_bytes())))
}

/// Each page uses a fresh transaction pinned to the preview's catalog revision.
pub(in crate::managed_catalog::control) async fn release_impact_page_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    revision: &str,
    after: Option<&[u8]>,
) -> Result<Page<crate::library_release::ReleaseReplicaImpact>> {
    use crate::library_release::ReleaseReplicaImpact;
    if release_revision_at(tr, ns).await? != revision {
        return Err(CatalogError::ReleasePreviewChanged);
    }
    let mut prefix = domain(b'm');
    prefix.extend_from_slice(ns.as_bytes());
    let page = read_page(tr, &prefix, after, 16, false).await?;
    let mut parents = BTreeMap::<Uuid, Vec<Uuid>>::new();
    for (key, raw) in page.items {
        let member = uuid_from(&key[prefix.len()..])?;
        parents.entry(uuid_from(&raw)?).or_default().push(member);
    }
    let mut items = Vec::with_capacity(parents.len());
    for (id, members) in parents {
        let creation = read_at(tr, id).await?.ok_or(CatalogError::Incomplete)?;
        let local = creation
            .input
            .members
            .iter()
            .filter(|member| member.namespace == ns && member.library_serial == serial)
            .collect::<Vec<_>>();
        if members
            .iter()
            .any(|id| !local.iter().any(|member| member.pool_id == *id))
        {
            return Err(CatalogError::Corrupt("多副本池成员索引与原请求不符"));
        }
        for member in &local {
            require_member(tr, id, member).await?;
        }
        let other_libraries = creation
            .input
            .members
            .iter()
            .filter(|member| member.library_serial != serial)
            .map(|member| member.library_serial.clone())
            .collect::<BTreeSet<_>>();
        if other_libraries.is_empty() || creation.failed {
            continue;
        }
        items.push(ReleaseReplicaImpact {
            id,
            name: creation.input.name,
            local_members: local
                .into_iter()
                .map(|member| member.name.clone())
                .collect(),
            other_libraries: other_libraries.into_iter().collect(),
        });
    }
    Ok(Page {
        items,
        next: page.next,
    })
}

pub(in crate::managed_catalog::control) async fn parent_at(
    tr: &Transaction,
    ns: Uuid,
    pool: Uuid,
) -> Result<Option<Uuid>> {
    tr.get(&ownership_key(ns, pool), false)
        .await?
        .map(|raw| uuid_from(&raw))
        .transpose()
}

pub(in crate::managed_catalog::control) async fn require_independent_at(
    tr: &Transaction,
    ns: Uuid,
    pool: Uuid,
) -> Result<()> {
    if parent_at(tr, ns, pool).await?.is_some() {
        return Err(CatalogError::Invalid(
            "多副本池底层池不能独立变更或访问文件",
        ));
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn require_reclaim_at(
    tr: &Transaction,
    ns: Uuid,
    pool: Uuid,
    unassign: bool,
) -> Result<()> {
    if let Some(id) = parent_at(tr, ns, pool).await? {
        let parent = read_at(tr, id).await?.ok_or(CatalogError::Incomplete)?;
        if !parent.published || unassign {
            return Err(CatalogError::Invalid(
                "多副本池只允许已发布成员在本池内回收",
            ));
        }
    }
    Ok(())
}

fn require_configured(
    input: &CreateReplicatedPool,
    routes: &BTreeMap<String, ActiveLibraryRoute>,
) -> Result<()> {
    require_replica_routes(input, routes).map_err(|error| match error {
        CatalogError::ReplicaRouteUnavailable => CatalogError::Invalid("底层池物理带库未配置"),
        other => other,
    })
}

// Missing local executors are retryable only for valid catalog members.
// Keep explicitly scoped queries on require_configured.
async fn require_mutation_routes(
    tr: &Transaction,
    input: &CreateReplicatedPool,
    routes: &BTreeMap<String, ActiveLibraryRoute>,
) -> Result<()> {
    for member in &input.members {
        require_catalog_member(tr, member, Some(routes)).await?;
    }
    require_replica_routes(input, routes)
}

// Check every identity first so member order cannot hide a namespace conflict.
fn require_replica_routes(
    input: &CreateReplicatedPool,
    routes: &BTreeMap<String, ActiveLibraryRoute>,
) -> Result<()> {
    let mut missing = false;
    for member in &input.members {
        match routes.get(&member.library_serial) {
            None => missing = true,
            Some(route) if route.route.namespace != member.namespace => {
                return Err(CatalogError::Invalid("底层池目录命名空间与物理带库不符"));
            }
            _ => {}
        }
    }
    if missing {
        return Err(CatalogError::ReplicaRouteUnavailable);
    }
    Ok(())
}

async fn require_query_members(
    tr: &Transaction,
    input: &CreateReplicatedPool,
    configured: Option<&BTreeMap<String, ActiveLibraryRoute>>,
) -> Result<()> {
    if let Some(configured) = configured {
        return require_configured(input, configured);
    }
    for member in &input.members {
        require_catalog_member(tr, member, None).await?;
    }
    Ok(())
}

async fn require_catalog_member(
    tr: &Transaction,
    member: &ReplicatedPoolMember,
    legacy_routes: Option<&BTreeMap<String, ActiveLibraryRoute>>,
) -> Result<ActiveLibraryRoute> {
    let serial = &member.library_serial;
    if let Some(raw) = tr
        .get(&library_registry::library_key(serial), false)
        .await?
    {
        let library = library_registry::decode_library(&raw)?;
        if library.changer_serial != *serial || library.namespace != member.namespace {
            return Err(CatalogError::Invalid("底层池与受管物理带库清单不符"));
        }
    } else if legacy_routes
        .and_then(|routes| routes.get(serial))
        .is_none_or(|route| route.route.namespace != member.namespace)
    {
        return Err(CatalogError::Invalid("底层池物理带库未配置"));
    }
    let (route, _, _) = routing::require_expected_active_route(tr, serial, None).await?;
    if route.route.namespace != member.namespace {
        return Err(CatalogError::Invalid("底层池目录命名空间与物理带库不符"));
    }
    Ok(route)
}

async fn owner_at(tr: &Transaction, serial: &str) -> Result<u64> {
    let raw = tr
        .get(&owner_key(serial), false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if raw.len() != 8 || read_u64(&raw) == 0 {
        return Err(CatalogError::Corrupt("多副本成员带库 owner 轮次无效"));
    }
    Ok(read_u64(&raw))
}

async fn require_member(
    tr: &Transaction,
    parent: Uuid,
    member: &ReplicatedPoolMember,
) -> Result<()> {
    if parent_at(tr, member.namespace, member.pool_id).await? != Some(parent) {
        return Err(CatalogError::Corrupt("多副本池缺少底层池所有权"));
    }
    Ok(())
}

pub(super) async fn has_conflict(tr: &Transaction, id: Uuid) -> Result<bool> {
    requests::prefix_has_rows(tr, &task_key(id, b'c')).await
}

pub(super) async fn creation_failed_at(tr: &Transaction, id: Uuid) -> Result<bool> {
    Ok(read_at(tr, id)
        .await?
        .ok_or(CatalogError::Corrupt("多副本池原任务缺失"))?
        .failed)
}

pub(super) async fn fail_creation_at(tr: &Transaction, id: Uuid) -> Result<()> {
    let mut creation = read_at(tr, id)
        .await?
        .ok_or(CatalogError::Corrupt("多副本池原任务缺失"))?;
    if creation.published {
        return Err(CatalogError::Corrupt(
            "已发布的多副本池仍有失败的创建子任务",
        ));
    }
    if !creation.failed {
        let key = name_key(&creation.input.name);
        if tr.get(&key, false).await?.as_deref() != Some(id.as_bytes().as_slice()) {
            return Err(CatalogError::Corrupt("多副本池名称索引与原任务不符"));
        }
        tr.clear(&key);
        creation.failed = true;
        save_creation(tr, &creation)?;
    }
    Ok(())
}

pub(super) async fn try_publish_at(tr: &Transaction, id: Uuid) -> Result<bool> {
    let mut creation = read_at(tr, id)
        .await?
        .ok_or(CatalogError::Corrupt("多副本池原任务缺失"))?;
    if creation.published || creation.failed || has_conflict(tr, id).await? {
        return Ok(false);
    }
    for member in &creation.input.members {
        require_member(tr, id, member).await?;
        match routing::require_active_namespace(tr, &member.library_serial).await {
            Ok(ns) if ns == member.namespace => {}
            Ok(_) | Err(CatalogError::Incomplete) => return Ok(false),
            Err(error) => return Err(error),
        }
        if !selected_pool::replicated_ready_at(tr, member.namespace, member.pool_id, id).await? {
            return Ok(false);
        }
    }
    for member in &creation.input.members {
        selected_pool::release_replicated_at(tr, member.namespace, member.pool_id, id).await?;
    }
    creation.published = true;
    save_creation(tr, &creation)?;
    Ok(true)
}

async fn view_at(tr: &Transaction, creation: &Creation, current_scope: bool) -> Result<Value> {
    let input = &creation.input;
    let mut members = Vec::with_capacity(input.members.len());
    let mut domains = BTreeMap::<&str, Vec<Uuid>>::new();
    for member in &input.members {
        require_member(tr, input.id, member).await?;
        let mut row =
            selected_pool::replicated_status_at(tr, member.namespace, member.pool_id, input.id)
                .await?;
        row["pool_id"] = json!(member.pool_id);
        row["original_logical_library"] = json!(member.logical_library);
        if current_scope {
            row["logical_library"] = json!(
                logical_libraries::pool_library_at(
                    tr,
                    member.namespace,
                    &member.library_serial,
                    member.pool_id,
                )
                .await?
            );
        }
        if !creation.published
            && !matches!(
                row["status"].as_str(),
                Some("succeeded" | "blocked" | "failed" | "cancelled")
            )
        {
            let owner = if routing::drive_mode_at(tr, &member.library_serial).await? {
                crate::managed_catalog::drive_ownership::recall::ready_changer_at(
                    tr,
                    member.namespace,
                    &member.library_serial,
                )
                .await?
                .map_or(0, |claim| claim.round)
            } else {
                owner_at(tr, &member.library_serial).await?
            };
            row["current_owner_epoch"] = json!(owner);
            row["inventory_status"] = json!(
                logical_libraries::pool_creation_inventory_status(
                    tr,
                    member.namespace,
                    &member.library_serial,
                    owner,
                )
                .await?
            );
        }
        if !creation.published && row["status"] == "succeeded" {
            row["status"] = json!("prepared");
            row["pool"] = Value::Null;
        }
        domains
            .entry(&member.library_serial)
            .or_default()
            .push(member.pool_id);
        members.push(row);
    }
    let conflict = files::conflict_at(tr, input.id).await?;
    let status = if creation.published {
        "succeeded"
    } else if creation.failed
        && members
            .iter()
            .all(|row| matches!(row["status"].as_str(), Some("failed" | "cancelled")))
    {
        if members.iter().any(|row| row["status"] == "failed") {
            "failed"
        } else {
            "cancelled"
        }
    } else if members
        .iter()
        .any(|row| row["active_tape"]["progress"]["phase"] == "format_result_pending")
    {
        "result_unknown"
    } else if conflict.is_some() || members.iter().any(|row| row["status"] == "blocked") {
        "blocked"
    } else if members.iter().any(|row| {
        row["inventory_status"]
            .as_str()
            .is_some_and(|state| state != "current")
    }) {
        "waiting_library"
    } else {
        "running"
    };
    Ok(json!({
        "version": 1, "id": input.id, "name": input.name, "created_at_millis": input.created_at_millis,
        "status": status, "members": members, "conflict": conflict,
        "failure_domains": domains.into_iter().map(|(serial, ids)| json!({"library_serial":serial,"pool_ids":ids})).collect::<Vec<_>>(),
    }))
}

impl ManagedCatalog {
    /// Attach pre-imported empty simulated member pools for data-plane tests.
    /// Pool creation and import are covered independently by the real API tests.
    #[cfg(test)]
    pub(crate) async fn fixture_attach_replica_members(&self, input: CreateReplicatedPool) {
        validate(&input).unwrap();
        let tr = self.db.create_trx().unwrap();
        for member in &input.members {
            assert!(
                parent_at(&tr, member.namespace, member.pool_id)
                    .await
                    .unwrap()
                    .is_none()
            );
            tr.set(
                &ownership_key(member.namespace, member.pool_id),
                input.id.as_bytes(),
            );
        }
        tr.set(&name_key(&input.name), input.id.as_bytes());
        save_creation(
            &tr,
            &Creation {
                input,
                published: true,
                failed: false,
            },
        )
        .unwrap();
        tr.commit().await.unwrap();
    }

    #[cfg(test)]
    pub(crate) async fn publish_test_replicated_pool(&self, id: Uuid) {
        let tr = self.db.create_trx().unwrap();
        assert!(try_publish_at(&tr, id).await.unwrap());
        tr.commit().await.unwrap();
    }

    pub(crate) async fn require_independent_file_pool(&self, ns: Uuid, pool: Uuid) -> Result<()> {
        let tr = self.db.create_trx()?;
        require_independent_at(&tr, ns, pool).await
    }

    pub(crate) async fn admit_replicated_pool(
        &self,
        input: &CreateReplicatedPool,
        routes: &BTreeMap<String, ActiveLibraryRoute>,
    ) -> Result<Value> {
        validate(input)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        if let Some(saved) = read_at(&tr, input.id).await? {
                            if saved.input != *input {
                                return Err(CatalogError::IdempotencyMismatch);
                            }
                            require_query_members(&tr, &saved.input, None).await?;
                            return view_at(&tr, &saved, false).await;
                        }
                        require_mutation_routes(&tr, input, routes).await?;
                        let name = name_key(&input.name);
                        if tr.get(&name, false).await?.is_some() {
                            return Err(CatalogError::Invalid("多副本池名称已存在"));
                        }
                        for member in &input.members {
                            let route = routes[&member.library_serial];
                            let (ns, owner) = logical_libraries::selection_authority_at(
                                &tr,
                                &member.library_serial,
                                route,
                                &member.tapes,
                            )
                            .await?;
                            require_independent_at(&tr, ns, member.pool_id).await?;
                            let status = selected_pool::admit_at(
                                &tr,
                                ns,
                                owner,
                                member.logical_library,
                                &pool_record(input, member),
                                selected_pool::TapeSelection {
                                    barcodes: &member.tapes,
                                    confirm_format: member.confirm_format,
                                },
                                Some(input.id),
                            )
                            .await?;
                            if status["status"] == "blocked" {
                                return Err(CatalogError::ReplicatedSelectionBlocked(status));
                            }
                            tr.set(&ownership_key(ns, member.pool_id), input.id.as_bytes());
                        }
                        let creation = Creation {
                            input: input.clone(),
                            published: false,
                            failed: false,
                        };
                        tr.set(&name, input.id.as_bytes());
                        save_creation(&tr, &creation)?;
                        view_at(&tr, &creation, false).await
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn replicated_pool_status(
        &self,
        id: Uuid,
        routes: Option<&BTreeMap<String, ActiveLibraryRoute>>,
    ) -> Result<Option<Value>> {
        let tr = self.db.create_trx()?;
        let Some(creation) = read_at(&tr, id).await? else {
            return Ok(None);
        };
        require_query_members(&tr, &creation.input, routes).await?;
        view_at(&tr, &creation, true).await.map(Some)
    }

    pub(crate) async fn replicated_pool_files(
        &self,
        id: Uuid,
        after: Option<&str>,
        limit: usize,
        routes: Option<&BTreeMap<String, ActiveLibraryRoute>>,
    ) -> Result<Option<Value>> {
        let tr = self.db.create_trx()?;
        let Some(creation) = read_at(&tr, id).await? else {
            return Ok(None);
        };
        require_query_members(&tr, &creation.input, routes).await?;
        if !creation.published {
            return Err(CatalogError::PoolImporting);
        }
        files::page(&tr, id, after, limit).await.map(Some)
    }

    pub(crate) async fn resolve_replicated_pool_conflict(
        &self,
        id: Uuid,
        choice: &ResolveReplicatedPoolConflict,
        routes: &BTreeMap<String, ActiveLibraryRoute>,
    ) -> Result<Option<Value>> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let Some(creation) = read_at(&tr, id).await? else {
                            return Ok(None);
                        };
                        if creation.failed {
                            return Err(CatalogError::Invalid("原多副本池创建已失败"));
                        }
                        if choice.version != 1
                            || choice.volume_uuid.is_nil()
                            || choice.revision == 0
                        {
                            return Err(CatalogError::Invalid("冲突处理版本或来源卷 UUID 无效"));
                        }
                        if let Some(saved) = files::resolution_at(&tr, id, choice).await? {
                            for member in &creation.input.members {
                                require_catalog_member(&tr, member, Some(routes)).await?;
                            }
                            if saved != *choice {
                                return Err(CatalogError::IdempotencyMismatch);
                            }
                            return view_at(&tr, &creation, true).await.map(Some);
                        }
                        require_mutation_routes(&tr, &creation.input, routes).await?;
                        files::resolve_at(&tr, id, choice).await?;
                        if try_publish_at(&tr, id).await? {
                            let published = Creation {
                                published: true,
                                ..creation
                            };
                            view_at(&tr, &published, true).await.map(Some)
                        } else {
                            view_at(&tr, &creation, true).await.map(Some)
                        }
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}

impl ManagedCatalog {
    pub(crate) async fn replica_bucket_routes(
        &self,
        pool: Uuid,
        configured: Option<&BTreeMap<String, ActiveLibraryRoute>>,
    ) -> Result<Option<BTreeMap<String, ActiveLibraryRoute>>> {
        let tr = self.db.create_trx()?;
        let Some(creation) = read_at(&tr, pool).await?.filter(|c| c.published) else {
            return Ok(None);
        };
        // Static gateways must stay inside their configured scope. Dynamic gateways
        // resolve only this pool's members at the same read version as publication.
        if let Some(routes) = configured
            && require_configured(&creation.input, routes).is_err()
        {
            return Ok(None);
        }
        let mut routes = BTreeMap::new();
        for member in &creation.input.members {
            let serial = &member.library_serial;
            if !routes.contains_key(serial) {
                let route = match configured {
                    Some(configured) => configured[serial],
                    None => require_catalog_member(&tr, member, None).await?,
                };
                routes.insert(serial.clone(), route);
            }
            if routes[serial].route.namespace != member.namespace {
                return Err(CatalogError::Incomplete);
            }
        }
        Ok(Some(routes))
    }

    pub(crate) async fn replicated_buckets(
        &self,
        routes: &BTreeMap<String, ActiveLibraryRoute>,
        after: Option<&[u8]>,
    ) -> Result<Page<(Uuid, u64)>> {
        let tr = self.db.create_trx()?;
        let prefix = domain(b'i');
        let page = read_page(&tr, &prefix, after, 100, false).await?;
        let mut items = Vec::new();
        for (key, raw) in page.items {
            let id = uuid_from(&key[prefix.len()..])?;
            let creation: Creation = decode(&raw)?;
            if creation.input.id != id || validate(&creation.input).is_err() {
                return Err(CatalogError::Corrupt("多副本池记录与原请求身份不符"));
            }
            if creation.published && require_configured(&creation.input, routes).is_ok() {
                items.push((id, creation.input.created_at_millis));
            }
        }
        Ok(Page {
            items,
            next: page.next,
        })
    }
}

#[cfg(test)]
mod query_tests {
    use super::*;
    use crate::client::fdb::FdbClient;
    use crate::daemon::http::catalog::{metadata_only_router, metadata_only_scoped_router};
    use std::sync::Arc;

    impl ManagedCatalog {
        pub(crate) async fn onboard_test_replica_member(
            &self,
            serial: &str,
            ns: Uuid,
        ) -> (ActiveLibraryRoute, Uuid) {
            use crate::logical_library::{CreateLogicalLibrary, LogicalLibraryResources};
            use crate::managed_catalog::DeviceClaim;

            let drive = format!("META-D-{ns}");
            let route = self
                .onboard_test_library_with_drives(serial, ns, &[&drive])
                .await
                .unwrap();
            let claim = DeviceClaim { node: 1, round: 1 };
            self.fence_test_changer(serial, route, claim).await.unwrap();
            self.record_changer_inventory(serial, route, claim, &serde_json::json!({
                "library_serial":serial, "owner":1, "round":1,
                "observed_at":crate::ltfs::label::ltfs_time_now(),
                "volumes":[], "drives":[{"serial":drive,"address":1,"barcode":null}],
                "num_of_slots":1, "num_of_ieslots":0, "slot_layout":{"storage_start":1001,"ie_start":0},
                "scsi_vendor_id":"IBM", "scsi_product_id":"TEST", "scsi_firmware_revision":"1",
            })).await.unwrap();
            let logical = Uuid::new_v4();
            assert!(matches!(
                self.create_logical_library(
                    serial,
                    route,
                    None,
                    CreateLogicalLibrary {
                        version: 1,
                        id: logical,
                        name: "logical".into(),
                        resources: LogicalLibraryResources {
                            drives: vec![drive],
                            storage_slots: vec![1001],
                            ie_slots: vec![]
                        },
                    }
                )
                .await
                .unwrap(),
                LogicalLibraryCreation::Created(_)
            ));
            (route, logical)
        }
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；仅访问回环 HTTP"]
    async fn metadata_replica_queries_resolve_new_members_without_a_list_request() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
        let unscoped = metadata_only_router(catalog.clone(), BTreeMap::new());
        let id = Uuid::new_v4();
        let mut members = Vec::new();
        let mut routes = BTreeMap::new();
        for side in ["A", "B"] {
            let namespace = Uuid::new_v4();
            let serial = format!("META-REPLICA-{side}-{namespace}");
            let (route, logical) = catalog
                .onboard_test_replica_member(&serial, namespace)
                .await;
            members.push(ReplicatedPoolMember {
                library_serial: serial.clone(),
                namespace,
                logical_library: Some(logical),
                pool_id: Uuid::new_v4(),
                name: format!("member-{side}"),
                tapes: vec![],
                confirm_format: false,
            });
            routes.insert(serial, route);
        }
        let scoped = metadata_only_scoped_router(
            catalog.clone(),
            routes.clone(),
            Some(members[0].library_serial.clone()),
        );
        let input = CreateReplicatedPool {
            version: 1,
            id,
            name: format!("metadata-{id}"),
            created_at_millis: 1,
            members,
        };
        let release_member = &input.members[0];
        let serial = &release_member.library_serial;
        let route = routes[serial];
        let stale = catalog
            .preview_drive_ha_release(serial, route)
            .await
            .unwrap();
        assert!(stale.replicated_pools.is_empty());
        catalog
            .admit_replicated_pool(&input, &routes)
            .await
            .unwrap();
        let tr = catalog.db.create_trx().unwrap();
        assert!(try_publish_at(&tr, id).await.unwrap());
        tr.commit().await.unwrap();

        let preview = catalog
            .preview_drive_ha_release(serial, route)
            .await
            .unwrap();
        assert_eq!(preview.replicated_pools.len(), 1);
        let impact = &preview.replicated_pools[0];
        assert_eq!(impact.id, input.id);
        assert_eq!(impact.name, input.name);
        assert_eq!(impact.local_members, [release_member.name.as_str()]);
        assert_eq!(
            impact.other_libraries,
            [input.members[1].library_serial.as_str()]
        );
        let release = Uuid::new_v4();
        assert!(matches!(
            catalog
                .begin_drive_ha_release_with_preview(serial, route, release, Some(&stale.basis))
                .await,
            Err(error) if matches!(error.domain(), CatalogError::ReleasePreviewChanged)
        ));
        assert!(
            catalog
                .library_handoff(serial, route, Some(release))
                .await
                .unwrap()
                .is_none()
        );

        // Create publishes the ordinary index row with the pool. Its presence
        // must never authorize ordinary access to the released replica members.
        let tr = catalog.db.create_trx().unwrap();
        for member in &input.members {
            let bucket = crate::daemon::http::s3::logical_bucket_name(
                &member.library_serial,
                member.logical_library.unwrap(),
                member.pool_id,
            );
            assert!(
                s3_buckets::matching_key(
                    &tr,
                    &member.library_serial,
                    member.namespace,
                    member.pool_id,
                    member.logical_library
                )
                .await
                .unwrap()
                .is_some()
            );
            assert!(matches!(
                catalog
                    .indexed_s3_bucket(&bucket, Some(&routes))
                    .await
                    .unwrap(),
                S3BucketLookup::Ineligible
            ));
        }

        // Simulate a missing registry entry without changing the published fixture.
        {
            let tr = catalog.db.create_trx().unwrap();
            let member = &input.members[1];
            tr.clear(&library_registry::library_key(&member.library_serial));
            assert_eq!(
                routing::require_active_namespace(&tr, &member.library_serial)
                    .await
                    .unwrap(),
                member.namespace
            );
            assert!(matches!(
                require_query_members(&tr, &input, None).await,
                Err(CatalogError::Invalid("底层池物理带库未配置"))
            ));
        }

        let operation = Uuid::new_v4();
        let archive = crate::replicated_pool::ReplicatedArchive {
            operation,
            path: "/cancelled".into(),
            previous: None,
            size: 1,
            sha256: [42; 32],
        };
        catalog
            .admit_replica_archive(id, &archive, &routes)
            .await
            .unwrap();
        let terminal = catalog
            .replica_archive_status(id, operation, true, &routes)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(terminal["status"], "cancelled");
        // An owner with configured routes must still require the physical
        // registry for genuine logical-library members. The whole-library
        // compatibility route cannot substitute for a missing registry row.
        let registry_key = library_registry::library_key(&input.members[1].library_serial);
        let tr = catalog.db.create_trx().unwrap();
        let registration = tr.get(&registry_key, false).await.unwrap().unwrap();
        tr.clear(&registry_key);
        tr.commit().await.unwrap();
        assert!(matches!(
            catalog.owner_archive_status(id, operation, &routes).await,
            Err(error) if matches!(error.domain(), CatalogError::Invalid("底层池物理带库未配置"))
        ));
        let tr = catalog.db.create_trx().unwrap();
        tr.set(&registry_key, &registration);
        tr.commit().await.unwrap();
        assert_eq!(
            catalog
                .owner_archive_status(id, operation, &routes)
                .await
                .unwrap()
                .unwrap(),
            terminal
        );
        let first_member = &input.members[0].library_serial;
        let partial = crate::daemon::http::catalog::drive_ha_router_with_registry(
            catalog.clone(),
            crate::daemon::http::DynamicLibraryRegistry::from_routes(BTreeMap::from([(
                first_member.clone(),
                routes[first_member],
            )])),
            Default::default(),
            Some(Default::default()),
        )
        .unwrap();
        for (router, allowed, replay) in [
            (unscoped, true, None),
            (scoped, false, None),
            (partial.clone(), true, Some(input.clone())),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            tokio::task::spawn_blocking(move || {
                let client = FdbClient::new([address]).unwrap();
                if let Some(mut request) = replay {
                    let receipt = client.replicated_archive_status(id, operation).unwrap();
                    assert_eq!(receipt["status"], "cancelled");
                    let root = client.replicated_file_stat(id, "/").unwrap().unwrap();
                    assert_eq!(root["kind"], "directory");
                    client.replicated_children(id, "/", None).unwrap();
                    assert_eq!(
                        client.create_replicated_pool(&request).unwrap()["status"],
                        "succeeded"
                    );
                    request.name.push_str("-conflict");
                    assert!(matches!(
                        client.create_replicated_pool(&request),
                        Err(crate::client::ClientError::Rejected { status: 409, .. })
                    ));
                }
                let files = client.replicated_pool_files(id, None, 10);
                let status = client.replicated_pool_status(id);
                if allowed {
                    assert_eq!(files.unwrap()["items"], json!([]));
                    assert_eq!(status.unwrap()["status"], "succeeded");
                } else {
                    assert!(files.is_err());
                    assert!(status.is_err());
                }
            })
            .await
            .unwrap();
            server.abort();
        }
        check_partial_archive_endpoints(catalog, id, routes, partial).await;
    }

    async fn check_partial_archive_endpoints(
        catalog: Arc<ManagedCatalog>,
        id: Uuid,
        routes: BTreeMap<String, ActiveLibraryRoute>,
        partial: axum::Router,
    ) {
        use crate::replicated_pool::ReplicatedArchive;
        use sha2::{Digest, Sha256};
        let full = crate::daemon::http::catalog::drive_ha_router_with_registry(
            catalog.clone(),
            crate::daemon::http::DynamicLibraryRegistry::from_routes(routes.clone()),
            Default::default(),
            Some(Default::default()),
        )
        .unwrap();
        async fn serve(router: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            (
                addr,
                tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }),
            )
        }
        let (first, a) = serve(partial).await;
        let (second, b) = serve(full).await;
        let input = ReplicatedArchive {
            operation: Uuid::new_v4(),
            path: "/body".into(),
            previous: None,
            size: 1,
            sha256: Sha256::digest(b"x").into(),
        };
        let waiting = catalog
            .admit_replica_archive(id, &input, &routes)
            .await
            .unwrap();
        // Exercise the SDK's ambiguous PUT boundary against a real partial
        // owner and a simulated peer. A generic 503 may follow a device write.
        let route = "/v1/fdb/replicated-pools/{id}/archives/{op}/members/{member}";
        let mut answered = waiting.clone();
        let member = Uuid::parse_str(answered["members"][1]["pool_id"].as_str().unwrap()).unwrap();
        answered["members"][1]["commit"] = json!({"pool_id":member});
        let (receiver, accepted) = serve(axum::Router::new().route(
            route,
            axum::routing::put(move |bytes: axum::body::Bytes| async move {
                assert_eq!(&bytes[..], b"x");
                answered.to_string()
            }),
        ))
        .await;
        let (unknown, uncertain) = serve(axum::Router::new().route(
            route,
            axum::routing::put(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }),
        ))
        .await;
        let partial_addr = first.clone();
        let original = input.clone();
        tokio::task::spawn_blocking(move || {
            let path = std::env::temp_dir().join(format!("member-{}", original.operation));
            std::fs::write(&path, b"x").unwrap();
            let file = std::fs::File::open(&path).unwrap();
            std::fs::remove_file(path).unwrap();
            let ambiguous = FdbClient::new([unknown, receiver.clone()]).unwrap();
            assert!(matches!(
                ambiguous.upload_replicated_member(id, &original, member, &file),
                Err(crate::client::ClientError::Indeterminate(_))
            ));
            let reader = FdbClient::new([partial_addr, receiver]).unwrap();
            reader
                .upload_replicated_member(id, &original, member, &file)
                .unwrap();
        })
        .await
        .unwrap();
        accepted.abort();
        uncertain.abort();
        let cancelling = ReplicatedArchive {
            operation: Uuid::new_v4(),
            path: "/abort".into(),
            ..input.clone()
        };
        catalog
            .admit_replica_archive(id, &cancelling, &routes)
            .await
            .unwrap();
        archive::stage_job(&catalog, id, cancelling.operation, true).await;
        let client = FdbClient::new([first.clone(), second]).unwrap();
        let op = input.operation;
        tokio::task::spawn_blocking(move || {
            assert_eq!(client.replicated_archive_status(id, op).unwrap(), waiting);
            assert_eq!(
                client
                    .replicated_archive_status(id, cancelling.operation)
                    .unwrap()["status"],
                "cancelled"
            );
        })
        .await
        .unwrap();
        archive::stage_job(&catalog, id, op, false).await;
        let receipt = catalog
            .replica_archive_status(id, op, false, &routes)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt["status"], "committed");
        // The partial owner serves real FDB stat. Only the fallback body is simulated.
        let (body, c) = serve(axum::Router::new().route(
            "/v1/fdb/replicated-pools/{id}/file",
            axum::routing::get(|| async { "x" }),
        ))
        .await;
        tokio::task::spawn_blocking(move || {
            let reader = FdbClient::new([first.clone(), body]).unwrap();
            let output = std::env::temp_dir().join(format!("replica-{op}"));
            assert_eq!(
                reader
                    .download_replicated_new(id, "/body", None, &output)
                    .unwrap(),
                1
            );
            assert_eq!(std::fs::read(&output).unwrap(), b"x");
            // The successful response was lost. A single partial endpoint
            // must return the original receipt without preparing a new upload.
            let replay = FdbClient::new([first])
                .unwrap()
                .with_timeouts(std::time::Duration::ZERO, std::time::Duration::from_secs(3));
            assert_eq!(
                replay
                    .archive_replicated(id, &input, Some(&output))
                    .unwrap(),
                receipt
            );
            let mut changed = input.clone();
            changed.sha256[0] ^= 1;
            assert!(matches!(
                replay.admit_replicated_archive(id, &changed),
                Err(crate::client::ClientError::Rejected { status: 409, .. })
            ));
            assert_eq!(replay.replicated_archive_status(id, op).unwrap(), receipt);
            std::fs::remove_file(output).unwrap();
        })
        .await
        .unwrap();
        for task in [a, b, c] {
            task.abort();
        }
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；仅使用回环 HTTP 和导入证明夹具"]
    async fn conflict_receipt_replays_on_owner_missing_a_member() {
        use crate::daemon::http::{DynamicLibraryRegistry, catalog::drive_ha_router_with_registry};

        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
        let id = Uuid::new_v4();
        let mut input = CreateReplicatedPool {
            version: 1,
            id,
            name: format!("conflicts-{id}"),
            created_at_millis: 1,
            members: Vec::new(),
        };
        let mut routes = BTreeMap::new();
        for side in ["A", "B"] {
            let namespace = Uuid::new_v4();
            let serial = format!("REPLAY-{side}-{namespace}");
            let (route, logical) = catalog
                .onboard_test_replica_member(&serial, namespace)
                .await;
            input.members.push(ReplicatedPoolMember {
                library_serial: serial.clone(),
                namespace,
                logical_library: Some(logical),
                pool_id: Uuid::new_v4(),
                name: format!("member-{side}"),
                tapes: vec![],
                confirm_format: false,
            });
            routes.insert(serial, route);
        }

        let first = &input.members[0].library_serial;
        let partial = BTreeMap::from([(first.clone(), routes[first])]);
        assert!(matches!(
            catalog.admit_replicated_pool(&input, &partial).await,
            Err(error) if matches!(error.domain(), CatalogError::ReplicaRouteUnavailable)
        ));
        let mut nodes = Vec::new();
        for routes in [routes, partial.clone()] {
            let app = drive_ha_router_with_registry(
                catalog.clone(),
                DynamicLibraryRegistry::from_routes(routes),
                Default::default(),
                Some(Default::default()),
            )
            .unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = listener.local_addr().unwrap().to_string();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            nodes.push((endpoint, server));
        }
        let endpoints = [nodes[1].0.clone(), nodes[0].0.clone()];
        let req = input.clone();
        tokio::task::spawn_blocking(move || {
            let client = FdbClient::new(endpoints).unwrap();
            let mut invalid = req.clone();
            invalid.members[1].namespace = Uuid::new_v4();
            assert!(matches!(
                client.create_replicated_pool(&invalid),
                Err(crate::client::ClientError::Rejected { status: 400, .. })
            ));
            client.create_replicated_pool(&req).unwrap();
        })
        .await
        .unwrap();

        // Model the verified import output without reading physical media.
        let path = "/conflict";
        let choices = [Uuid::new_v4(), Uuid::new_v4()];
        let tr = catalog.db.create_trx().unwrap();
        let mut creation = read_at(&tr, id).await.unwrap().unwrap();
        for (index, member) in creation.input.members.iter_mut().enumerate() {
            member.tapes.push(format!("RP000{index}L8"));
        }
        tr.set(&task_key(id, b'i'), &encode(&creation).unwrap());
        for (index, member) in creation.input.members.iter().enumerate() {
            files::record_at(
                &tr,
                id,
                path,
                files::Source {
                    library_serial: member.library_serial.clone(),
                    namespace: member.namespace,
                    pool_id: member.pool_id,
                    barcode: member.tapes[0].clone(),
                    volume_uuid: choices[index],
                    generation: 1,
                    index_sha256: [0; 32],
                    operation: Uuid::new_v4(),
                    file_uid: 1,
                    physical_path: path.into(),
                    tape_version: (1, 1),
                    content: files::Content {
                        kind: files::Kind::File,
                        sha256: [index as u8; 32],
                        length: 1,
                    },
                    symlink: None,
                },
            )
            .await
            .unwrap();
        }
        assert_eq!(
            files::conflict_at(&tr, id).await.unwrap().unwrap()["revision"],
            1
        );
        tr.commit().await.unwrap();

        let mut choice = ResolveReplicatedPoolConflict {
            version: 1,
            path: path.into(),
            revision: 1,
            volume_uuid: choices[1],
        };
        assert!(matches!(
            catalog
                .resolve_replicated_pool_conflict(id, &choice, &partial)
                .await,
            Err(error) if matches!(error.domain(), CatalogError::ReplicaRouteUnavailable)
        ));
        let primary = nodes[0].0.clone();
        let fallback = nodes[1].0.clone();
        tokio::task::spawn_blocking(move || {
            let primary = FdbClient::new([fallback.clone(), primary]).unwrap();
            let fallback = FdbClient::new([fallback]).unwrap();
            // First submission must fail over. A partial owner can replay the saved result.
            let first = primary
                .resolve_replicated_pool_conflict(id, &choice)
                .unwrap();
            assert!(first["conflict"].is_null(), "{first}");
            let replay = fallback
                .resolve_replicated_pool_conflict(id, &choice)
                .unwrap();
            assert_eq!(replay, first);
            choice.volume_uuid = choices[0];
            assert!(matches!(
                fallback.resolve_replicated_pool_conflict(id, &choice),
                Err(crate::client::ClientError::Rejected { status: 409, .. })
            ));
        })
        .await
        .unwrap();
        for (_, server) in nodes {
            server.abort();
        }
    }
}
