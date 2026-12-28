use super::*;
use crate::daemon::executor::OfflineLogicalLibraryInventory;

fn receipt_key(ns: Uuid, serial: &str, operation: Uuid) -> Vec<u8> {
    by_id(at(ns, serial, b'E'), operation)
}

/// Existing activation receipts retain the complete typed slot ranges and
/// verified drive serials, independent of later edits to the default library.
pub(super) async fn original_activation_resources(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<LogicalLibraryResources>> {
    let prefix = at(ns, serial, b'E');
    let page = read_page(tr, &prefix, None, 1, false).await?;
    if page.next.is_some() {
        return Err(CatalogError::Corrupt("带库存在多个启用回执"));
    }
    let Some((key, _)) = page.items.first() else {
        return Ok(None);
    };
    let operation = uuid_from(&key[prefix.len()..])?;
    let value = receipt_at(tr, ns, serial, operation)
        .await?
        .ok_or(CatalogError::Corrupt("启用回执索引与内容不符"))?;
    let logical = &value["logical_library"];
    if operation.is_nil()
        || logical["id"] != json!(operation)
        || logical["name"] != "default"
        || logical["revision"] != 1
    {
        return Err(CatalogError::Corrupt("启用回执缺少原默认逻辑带库"));
    }
    let resources = serde_json::from_value(logical["resources"].clone())
        .map_err(|_| CatalogError::Corrupt("启用回执资源编码无效"))?;
    Ok(Some(resources))
}

async fn receipt_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    operation: Uuid,
) -> Result<Option<Value>> {
    let Some(raw) = tr.get(&receipt_key(ns, serial, operation), false).await? else {
        return Ok(None);
    };
    let value: Value =
        serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("逻辑带库启用回执损坏"))?;
    if value["library_serial"] != serial
        || value["namespace"] != json!(ns)
        || value["operation"] != json!(operation)
        || value["status"] != "enabled"
    {
        return Err(CatalogError::Corrupt("逻辑带库启用回执的身份不符"));
    }
    Ok(Some(value))
}

fn check_original(value: Value, release: Uuid, expected_plan: Option<&str>) -> Result<Value> {
    if value["release"] != json!(release)
        || expected_plan.is_some_and(|plan| value["plan_sha256"] != plan)
    {
        return Err(CatalogError::Invalid(
            "启用 UUID 已用于不同的交还或迁移计划",
        ));
    }
    Ok(value)
}

impl ManagedCatalog {
    /// Produce an advisory preview without opening hardware or accepting a commit.
    pub async fn preview_blocked_logical_activation(
        &self,
        serial: &str,
        namespace: Uuid,
        operation: Uuid,
        release: Uuid,
        reason: &str,
    ) -> Result<Value> {
        if operation.is_nil() || release.is_nil() || operation == release {
            return Err(CatalogError::Invalid("原启用或交还 UUID 无效"));
        }
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, None).await?;
        if ns != namespace {
            return Err(CatalogError::Invalid("启用请求命名空间已改变"));
        }
        if let Some(saved) = receipt_at(&tr, ns, serial, operation).await? {
            return check_original(saved, release, None);
        }
        let mut reasons = vec![reason.to_owned()];
        if let Err(error) = management::handoff::require_drained_at(&tr, ns, serial).await {
            let detail = error.to_string();
            if !reasons.iter().any(|reason| reason.ends_with(&detail)) {
                reasons.push(detail);
            }
        }
        let prefix = pool_prefix(ns);
        let rows = read_page(&tr, &prefix, None, MAX_RESOURCES, false).await?;
        if rows.next.is_some() {
            return Err(CatalogError::Invalid("物理带库的池数量超过一次迁移容量"));
        }
        let mut pools = Vec::new();
        for (key, raw) in rows.items {
            let pool = decode_pool(uuid_from(&key[prefix.len()..])?, &raw)?;
            if pool.library_serial != serial {
                continue;
            }
            require_pool_library(&tr, ns, pool.id, serial).await?;
            active_pools::require_indexes(&tr, ns, &pool).await?;
            pools.push(json!({"id":pool.id,"name":pool.name,"revision":pool.revision}));
        }
        let (inventory, _) = library_observations::observations_at(&tr, ns, serial).await?;
        let resources = inventory
            .as_ref()
            .filter(|v| !v["slot_layout"].is_null())
            .map(observed_resources);
        Ok(
            json!({"version":1,"library_serial":serial,"namespace":ns,"operation":operation,
            "release":release,"status":"preview","blocking_reasons":reasons,
            "inventory_provenance":if inventory.is_some() {"persisted_observation"} else {"unavailable"},
            "inventory":inventory,"resources":resources,"pools":pools,"pool_count":pools.len(),
            "plan_sha256":null}),
        )
    }
    pub(crate) async fn find_original_logical_activation(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        operation: Uuid,
        release: Uuid,
        expected_plan: Option<&str>,
    ) -> Result<Option<Value>> {
        self.logical_library_activation_receipt(serial, route, operation)
            .await?
            .map(|value| check_original(value, release, expected_plan))
            .transpose()
    }

    pub(crate) async fn logical_library_activation_receipt(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        operation: Uuid,
    ) -> Result<Option<Value>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        receipt_at(&tr, ns, serial, operation).await
    }

    pub(crate) async fn publish_logical_library_activation(
        &self,
        route: ActiveLibraryRoute,
        proof: &OfflineLogicalLibraryInventory,
        operation: Uuid,
        expected_plan: Option<&str>,
    ) -> Result<Value> {
        let release = &proof.release;
        let serial = release.library_serial.as_str();
        let ns = release.namespace;
        let mut observation = library_observations::canonical_inventory(
            serial,
            release.owner_epoch,
            &proof.observation,
        )?;
        if observation["slot_layout"].is_null() {
            return Err(CatalogError::Incomplete);
        }
        let logical = CreateLogicalLibrary {
            version: 1,
            id: operation,
            name: "default".into(),
            resources: observed_resources(&observation),
        };
        // 预览和提交都读设备，忽略两次采集的时钟和节点号。
        for transient in ["observed_at", "owner"] {
            observation
                .as_object_mut()
                .expect("validated observation")
                .remove(transient);
        }
        self.db.run(|tr, _| {
            let mut logical = logical.clone();
            let observation = &observation;
            async move {
                requests::retry_result(
                    async {
                        if routing::require_expected_active_namespace(&tr, serial, Some(route)).await? != ns {
                            return Err(CatalogError::Invalid("启用请求命名空间已改变"));
                        }
                        if let Some(saved) = receipt_at(&tr, ns, serial, operation).await? {
                            return check_original(saved, release.operation, expected_plan);
                        }
                        let active = routing::active_key(serial);
                        let raw = tr.get(&active, false).await?.ok_or(CatalogError::Incomplete)?;
                        let live = routing::decode_live_active(&raw)?;
                        if live.mode != routing::HANDOFF_ROUTE_VERSION && !routing::is_drive_route(live.mode) {
                            return Err(CatalogError::Invalid("首次启用逻辑带库须采用受保护的交还路由"));
                        }
                        if release.phase != LibraryHandoffPhase::Released
                            || management::handoff::read_at(&tr, ns, serial, None).await?.as_ref() != Some(release)
                        {
                            return Err(CatalogError::Invalid("首次启用逻辑带库须引用当前已完成的原交还"));
                        }
                        management::handoff::require_drained_at(&tr, ns, serial).await?;
                        management::shared_ie::history::require_no_direct_history(&tr,serial).await?;
                        let shared = management::shared_ie::configured_ie_at(&tr, serial).await?;
                        logical.resources.ie_slots.retain(|slot| !shared.contains(slot));
                        logical.normalize().map_err(CatalogError::Invalid)?;
                        let encoded = serde_json::to_vec(&logical)
                            .map_err(|_| CatalogError::Invalid("默认逻辑带库无法编码"))?;
                        if encoded.len() > MAX_REQUEST_BYTES {
                            return Err(CatalogError::Invalid("默认逻辑带库的资源清单超过大小限制"));
                        }
                        let logical = &logical;
                        let encoded = &encoded;
                        for &kind in b"lnrpmcE" {
                            let prefix = at(ns, serial, kind);
                            if !read_page(&tr, &prefix, None, 1, false).await?.items.is_empty() {
                                return Err(CatalogError::Invalid("物理库已有逻辑带库配置，不能执行首次迁移"));
                            }
                        }

                        let pool_prefix = pool_prefix(ns);
                        let pool_rows = read_page(&tr, &pool_prefix, None, MAX_RESOURCES, false).await?;
                        if pool_rows.next.is_some() {
                            return Err(CatalogError::Invalid("物理带库的池数量超过一次迁移容量"));
                        }
                        let mut pools = Vec::new();
                        for (key, raw) in pool_rows.items {
                            let pool = decode_pool(uuid_from(&key[pool_prefix.len()..])?, &raw)?;
                            if pool.library_serial != serial { continue; }
                            require_pool_library(&tr, ns, pool.id, serial).await?;
                            active_pools::require_indexes(&tr, ns, &pool).await?;
                            pools.push(pool);
                        }
                        for medium in observation["volumes"].as_array().expect("validated volumes") {
                            let barcode = medium["barcode"].as_str().expect("validated barcode");
                            let Some(assignment) = ManagedCatalog::verified_assignment(&tr, serial, barcode).await? else { continue; };
                            if assignment.namespace != ns || !pools.iter().any(|pool| pool.id == assignment.pool_id) {
                                return Err(CatalogError::Corrupt("迁移库存的介质归属不在原物理带库池清单中"));
                            }
                            let planned = ManagedCatalog::native_device_home_at(&tr, ns, serial, barcode, Some(&assignment)).await?;
                            let observed_home = (medium["element_type"] == 4).then(|| medium["source_address"].as_u64()).flatten();
                            if planned.is_some_and(|home| !logical.resources.storage_slots.contains(&home))
                                || observed_home.is_some_and(|home| !logical.resources.storage_slots.contains(&(home as u16)))
                                || planned.zip(observed_home).is_some_and(|(home, observed)| u64::from(home) != observed)
                            {
                                return Err(CatalogError::Invalid("原介质的 home 与现场库存不一致，须先结清"));
                            }
                        }
                        let pool_list: Vec<_> = pools.iter().map(|p| json!({"id":p.id,"name":p.name,"revision":p.revision})).collect();
                        let mut report = json!({"version":1,"library_serial":serial,"namespace":ns,"operation":operation,
                            "status":"preview","release":release.operation,"logical_library":definition(logical, 1),
                            "inventory_provenance":"fresh_device", "blocking_reasons":[],
                            "pools":pool_list,"pool_count":pools.len()});
                        let plan = format!("{:x}", Sha256::digest(serde_json::to_vec(&json!({"report":report,"inventory":observation}))
                            .expect("已校验预览记录可编码")));
                        report["plan_sha256"] = json!(plan);
                        let Some(expected_plan) = expected_plan else { return Ok(report) };
                        if expected_plan != plan {
                            return Err(CatalogError::Invalid("库存或待迁移池已改变，请核对原操作 UUID 后重新预览"));
                        }

                        reconciliation::establish_layout(&tr, ns, serial, observation).await?;

                        for key in resource_keys(&at(ns, serial, b'r'), &logical.resources) {
                            tr.set(&key, logical.id.as_bytes());
                        }
                        tr.set(&by_name(at(ns, serial, b'n'), &logical.name), logical.id.as_bytes());
                        for &kind in b"lc" {
                            tr.set(&by_id(at(ns, serial, kind), logical.id), encoded);
                        }
                        tr.set(&by_id(at(ns, serial, b'v'), logical.id), &1u64.to_be_bytes());
                        for pool in &pools {
                            s3_buckets::record(&tr, serial, ns, pool.id, Some(logical.id)).await.map_err(notifications::atomic_error)?;
                            if let Some(key) = s3_buckets::matching_key(&tr, serial, ns, pool.id, None).await.map_err(notifications::atomic_error)? {
                                tr.clear(&key);
                            }
                            tr.set(&pool_binding_key(ns, serial, pool.id), logical.id.as_bytes());
                            tr.set(&pool_membership_key(ns, serial, logical.id, pool.id), b"");
                        }
                        if live.mode == routing::HANDOFF_ROUTE_VERSION {
                            tr.set(&active, &routing::change_live_mode(&raw, routing::LOGICAL_ROUTE_VERSION)?);
                        }
                        report["status"] = json!("enabled");
                        report.as_object_mut().expect("回执为 JSON 对象").remove("pools");
                        tr.set(&receipt_key(ns, serial, operation), report.to_string().as_bytes());
                        Ok(report)
                    }
                    .await,
                )
            }
        }).await?
    }
}
