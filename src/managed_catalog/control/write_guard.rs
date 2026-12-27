//! One fresh read version for each per-CDB upload-group authority check.
//! No proof is cached across device commands; the transport still checks PR,
//! runtime permission and the original authority before and after every CDB.
use super::*;
use futures_util::{StreamExt, TryStreamExt, stream};

// Bound outstanding metadata reads even for large write groups.
const GROUP_CHECK_CONCURRENCY: usize = 8;

impl ManagedCatalog {
    /// Check the whole original group in one coherent read-only transaction.
    /// A true entry means the exact original reservation or upgraded receipt
    /// exists. The caller must latch any disappearance after a previous check.
    pub async fn check_active_write_group(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        intents: &[ActiveFileIntent],
    ) -> Result<Vec<bool>> {
        if intents.is_empty() {
            return Err(CatalogError::Invalid("写入原请求组不能为空"));
        }
        let requests = intents
            .iter()
            .map(ActiveFileIntent::request)
            .collect::<Vec<_>>();
        for request in &requests {
            request.validate()?;
            if request.library_serial != serial || request.namespace != route.route.namespace {
                return Err(CatalogError::Invalid("写入原请求不属于当前库或命名空间"));
            }
        }
        let ns = route.route.namespace;
        let volume = intents[0].volume_id;
        if volume_write_binding::is_drive_epoch(owner)
            && intents
                .iter()
                .any(|intent| intent.volume_id != volume || intent.owner_epoch != owner)
        {
            return Err(CatalogError::OwnerFenced);
        }
        let tr = self.db.create_trx()?;
        // All these are read-only checks of the same original group at one
        // FDB read version. No result authorizes a CDB until *all* checks pass.
        let authority = async {
            if volume_write_binding::is_drive_epoch(owner) {
                volume_write_binding::require_write_execution_for_route(
                    &tr, serial, route, owner, volume,
                )
                .await
            } else {
                let ns = routing::require_runtime_active_owner(&tr, serial, route, owner).await?;
                let volumes: std::collections::BTreeSet<_> =
                    intents.iter().map(|i| i.volume_id).collect();
                for volume in volumes {
                    write_isolation::require_volume_at(&tr, volume).await?;
                }
                Ok(ns)
            }
        };
        let same_pool = requests[0].pool_id.filter(|pool| {
            requests.len() > 1
                && requests
                    .iter()
                    .all(|request| request.pool_id == Some(*pool))
        });
        let ordinary_pool = tokio::sync::OnceCell::new();
        let mut pools = std::collections::BTreeSet::new();
        let members = stream::iter(requests.iter().zip(intents).map(|(request, original)| {
            let pool = request.pool_id.filter(|pool| pools.insert(*pool));
            let tr = &tr;
            let ordinary_pool = &ordinary_pool;
            async move {
                let pool_check = async {
                    if let Some(pool) = pool {
                        let (library, idle) = tokio::join!(
                            require_pool_library(tr, ns, pool, serial),
                            reclaim::require_metadata_copy_idle_at(tr, ns, pool),
                        );
                        library?;
                        idle?;
                    }
                    Ok::<_, CatalogError>(())
                };
                let request_check = async {
                    if let Some(pool) = same_pool {
                        let (proof, identity) = tokio::join!(
                            ordinary_pool.get_or_init(|| async {
                                // Classification is an optimization only.
                                // Any unavailable proof takes the original
                                // exact member check, including its errors.
                                reclaim::ordinary_write_pool_at(tr, ns, pool, owner)
                                    .await
                                    .ok()
                                    .flatten()
                            }),
                            reclaim::write_group_member_has_reclaim_identity(tr, request),
                        );
                        if let Some(proof) = proof {
                            return proof.require_member(request, identity?).await;
                        }
                    }
                    reclaim::require_write_group_member_at(tr, request, owner).await
                };
                let (pool, request_check, current) = tokio::join!(
                    pool_check,
                    request_check,
                    reservation::active_file_attempt_at(tr, request),
                );
                pool?;
                request_check?;
                let current = current?;
                if current.as_ref().is_some_and(|current| current != original) {
                    return Err(CatalogError::Invalid("上传原物理尝试已改变"));
                }
                Ok(current.is_some())
            }
        }))
        .buffered(GROUP_CHECK_CONCURRENCY)
        .try_collect::<Vec<_>>();
        let (authority, lane, observed) = tokio::join!(
            authority,
            reclaim::require_write_group_lane_at(&tr, ns, serial, owner, &requests),
            members,
        );
        if authority? != ns {
            return Err(CatalogError::OwnerFenced);
        }
        lane?;
        observed
    }
}
