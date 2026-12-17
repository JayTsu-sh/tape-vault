//! Stable S3 bucket names index candidates. Pool metadata and scope remain authoritative.
use super::*;
use crate::daemon::http::s3::{bucket_name, logical_bucket_name};
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    serial: String,
    namespace: Uuid,
    pool: Uuid,
    logical: Option<Uuid>,
}

pub(crate) enum S3BucketLookup {
    Found(PoolRecord, Option<Uuid>),
    MissingIndex,
    Ineligible,
}

fn name_for_pool(serial: &str, pool: Uuid, logical: Option<Uuid>) -> String {
    match logical {
        Some(logical) => logical_bucket_name(serial, logical, pool),
        None => bucket_name(serial, &pool.to_string()),
    }
}

fn index_key(name: &str) -> Vec<u8> {
    let mut out = key(0x86);
    out.extend_from_slice(name.as_bytes());
    out
}

fn decode(raw: &[u8]) -> Result<Binding> {
    serde_json::from_slice(raw).map_err(|_| CatalogError::Corrupt("S3 桶索引格式无效"))
}

pub(in crate::managed_catalog::control) async fn record(
    tr: &Transaction,
    serial: &str,
    namespace: Uuid,
    pool: Uuid,
    logical: Option<Uuid>,
) -> Result<()> {
    let key = index_key(&name_for_pool(serial, pool, logical));
    let binding = Binding {
        serial: serial.into(),
        namespace,
        pool,
        logical,
    };
    if let Some(raw) = tr.get(&key, false).await? {
        let existing = decode(&raw)?;
        if existing.serial != binding.serial || existing.pool != pool || existing.logical != logical
        {
            return Err(CatalogError::Corrupt("S3 桶名称索引冲突"));
        }
        if existing == binding {
            return Ok(());
        }
    }
    tr.set(
        &key,
        &serde_json::to_vec(&binding).expect("S3 池身份可编码"),
    );
    Ok(())
}

pub(in crate::managed_catalog::control) async fn matching_key(
    tr: &Transaction,
    serial: &str,
    namespace: Uuid,
    pool: Uuid,
    logical: Option<Uuid>,
) -> Result<Option<Vec<u8>>> {
    let key = index_key(&name_for_pool(serial, pool, logical));
    let Some(raw) = tr.get(&key, false).await? else {
        return Ok(None);
    };
    let binding = decode(&raw)?;
    Ok((binding.serial == serial
        && binding.namespace == namespace
        && binding.pool == pool
        && binding.logical == logical)
        .then_some(key))
}

async fn verify(
    tr: &Transaction,
    binding: &Binding,
    route: ActiveLibraryRoute,
) -> Result<Option<PoolRecord>> {
    let ns = routing::require_expected_active_namespace(tr, &binding.serial, Some(route)).await?;
    if binding.namespace != ns {
        return Ok(None);
    }
    let key = pool_key(ns, binding.pool);
    let (logical, replica, unpublished, raw) = tokio::try_join!(
        logical_libraries::pool_library_at(tr, ns, &binding.serial, binding.pool),
        replicated_pools::parent_at(tr, ns, binding.pool),
        selected_pool::is_unpublished_at(tr, ns, binding.pool),
        async { Ok(tr.get(&key, false).await?) },
    )?;
    if logical != binding.logical || replica.is_some() || unpublished {
        return Ok(None);
    }
    let Some(raw) = raw else {
        return Ok(None);
    };
    let pool = decode_pool(binding.pool, &raw)?;
    tokio::try_join!(
        require_pool_library_for_record(tr, ns, &pool, &binding.serial),
        logical_libraries::require_business_scope_at(tr, ns, &binding.serial, binding.logical),
        active_pools::require_indexes(tr, ns, &pool),
    )?;
    Ok(Some(pool))
}

impl ManagedCatalog {
    #[cfg(test)]
    pub(crate) async fn forget_s3_bucket_index_for_test(&self, name: &str) {
        let tr = self.db.create_trx().unwrap();
        tr.clear(&index_key(name));
        tr.commit().await.unwrap();
    }

    pub(crate) async fn indexed_s3_bucket(
        &self,
        name: &str,
        routes: &std::collections::BTreeMap<String, ActiveLibraryRoute>,
    ) -> Result<S3BucketLookup> {
        let tr = self.db.create_trx()?;
        let Some(raw) = tr.get(&index_key(name), false).await? else {
            return Ok(S3BucketLookup::MissingIndex);
        };
        let binding = decode(&raw)?;
        if name_for_pool(&binding.serial, binding.pool, binding.logical) != name {
            return Err(CatalogError::Corrupt("S3 桶名与索引不符"));
        }
        let Some(&route) = routes.get(&binding.serial) else {
            return Ok(S3BucketLookup::Ineligible);
        };
        let pool = verify(&tr, &binding, route).await?;
        Ok(match pool {
            Some(pool) => S3BucketLookup::Found(pool, binding.logical),
            None if binding.namespace != route.route.namespace => S3BucketLookup::MissingIndex,
            None => S3BucketLookup::Ineligible,
        })
    }

    /// Resolve the hash of a pre-index pool by projecting only its ID and
    /// logical scope. Validate the sole matching candidate before using it.
    pub(crate) async fn legacy_s3_bucket(
        &self,
        name: &str,
        routes: &std::collections::BTreeMap<String, ActiveLibraryRoute>,
    ) -> Result<Option<(PoolRecord, Option<Uuid>)>> {
        for (serial, &route) in routes {
            let prefix = pool_prefix(route.route.namespace);
            let mut after = None;
            loop {
                let tr = self.db.create_trx()?;
                let ns =
                    routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
                let logical_business =
                    logical_libraries::logical_business_enabled_at(&tr, serial).await?;
                let page = read_page(&tr, &prefix, after.as_deref(), 100, false).await?;
                let mut candidates = Vec::with_capacity(page.items.len());
                for (key, value) in page.items {
                    let id = uuid_from(&key[prefix.len()..])?;
                    if decode_pool(id, &value)?.library_serial != *serial {
                        continue;
                    }
                    let binding = logical_business.then(|| {
                        tr.get(&logical_libraries::pool_binding_key(ns, serial, id), false)
                    });
                    candidates.push((id, binding));
                }
                for (id, binding) in candidates {
                    let logical = match binding {
                        Some(read) => match read.await? {
                            Some(value) => Some(uuid_from(&value)?),
                            None => continue,
                        },
                        None => None,
                    };
                    if name_for_pool(serial, id, logical) == name {
                        return Ok(self
                            .remember_s3_bucket(serial, route, id, logical)
                            .await?
                            .map(|pool| (pool, logical)));
                    }
                }
                after = page.next;
                if after.is_none() {
                    break;
                }
            }
        }
        Ok(None)
    }

    /// Backfill only a pre-existing pool whose binding still matches this request.
    async fn remember_s3_bucket(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        pool: Uuid,
        logical: Option<Uuid>,
    ) -> Result<Option<PoolRecord>> {
        let binding = Binding {
            serial: serial.into(),
            namespace: route.route.namespace,
            pool,
            logical,
        };
        self.db
            .run(|tr, _| {
                let binding = &binding;
                async move {
                    requests::retry_result(
                        async {
                            let current = verify(&tr, binding, route).await?;
                            if current.is_some() {
                                record(&tr, serial, binding.namespace, pool, logical).await?;
                            }
                            Ok(current)
                        }
                        .await,
                    )
                }
            })
            .await?
    }
}
