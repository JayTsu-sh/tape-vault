use super::*;
use crate::managed_catalog::drive_ownership::recall::DriveRecall;

async fn require_waiting(tr: &Transaction, task: &FilesystemNodeTask) -> Result<()> {
    control::logical_libraries::require_business_pool_at(
        tr,
        task.namespace,
        &task.library_serial,
        task.pool,
    )
    .await?;
    management::handoff::drive::require_unsealed(tr, task.namespace, &task.library_serial).await?;
    match task.state {
        FilesystemNodeTaskState::Queued => {
            require_pool_writable_in(tr, task.namespace, task.pool, true).await
        }
        FilesystemNodeTaskState::Prepared | FilesystemNodeTaskState::Writing
            if task.state == FilesystemNodeTaskState::Prepared
                || task.kind == FilesystemNodeTaskKind::Rename =>
        {
            if held_task_at(tr, task.namespace, task.pool).await?.as_ref() != Some(task) {
                return Err(CatalogError::OwnerFenced);
            }
            tape_import::require_app_pool_readable(tr, task.namespace, task.pool).await?;
            super::super::reclaim::require_pool_write_at(tr, task.namespace, task.pool).await
        }
        _ => Err(CatalogError::OwnerFenced),
    }
}

async fn usable_volume(
    tr: &Transaction,
    task: &FilesystemNodeTask,
    volume: Uuid,
) -> Result<Option<VolumePlacement>> {
    let Some(placement) = verified_placement(tr, volume).await?.filter(|value| {
        value.namespace == task.namespace
            && value.library_serial == task.library_serial
            && value.pool_id == task.pool
    }) else {
        return Ok(None);
    };
    if !ManagedCatalog::verified_assignment(tr, &task.library_serial, &placement.barcode)
        .await?
        .is_some_and(|value| value.volume_id == Some(volume) && value.allows_io())
    {
        return Ok(None);
    }
    match tape_monitor::require_data_writable(
        tr,
        task.namespace,
        &task.library_serial,
        &placement.barcode,
    )
    .await
    {
        Ok(()) => Ok(Some(placement)),
        Err(error) if matches!(error.domain(), CatalogError::MediaUnavailable) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(in crate::managed_catalog) async fn require_node_recall_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    epoch: u64,
    recall: &DriveRecall,
) -> Result<()> {
    let task = task_at(tr, serial, ns, epoch, recall.id)
        .await?
        .filter(|task| task.pool == recall.pool)
        .ok_or(CatalogError::OwnerFenced)?;
    require_waiting(tr, &task).await?;
    let placement = usable_volume(tr, &task, recall.volume)
        .await?
        .ok_or(CatalogError::MediaUnavailable)?;
    if task.state == FilesystemNodeTaskState::Writing {
        let raw = tr
            .get(&node_attempts::volume_key(recall.volume), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let node_claims::NodeVolumeClaim::Rename(value) = node_claims::decode(&raw)? else {
            return Err(CatalogError::OwnerFenced);
        };
        if value.epoch != task.request_epoch || value.operation != task.operation {
            return Err(CatalogError::OwnerFenced);
        }
        path_rename::require_prepared_volume_claim_at(tr, &placement, &value).await?;
    }
    Ok(())
}

async fn node_volume_page(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    pool: Uuid,
    after: Option<&[u8]>,
) -> Result<Page<Uuid>> {
    let prefix = control::pool_assignment_prefix(ns, pool);
    if after.is_some_and(|value| !value.starts_with(&prefix)) {
        return Err(CatalogError::Invalid("节点候选卷分页作用域无效"));
    }
    let page = read_page(tr, &prefix, after, 64, false).await?;
    let excluded =
        crate::managed_catalog::volume_write_binding::excluded_write_volumes(tr, ns, serial, false)
            .await?;
    let mut volumes = Vec::new();
    for (key, value) in page.items {
        let (_, library, barcode) = control::decode_namespace_assignment(ns, &key, &value)?;
        if library != serial {
            return Err(CatalogError::Corrupt("节点候选卷的池索引跨库"));
        }
        if let Some(volume) = ManagedCatalog::verified_assignment(tr, serial, &barcode)
            .await?
            .and_then(|value| value.volume_id)
            .filter(|id| !excluded.contains(id))
        {
            volumes.push(volume);
        }
    }
    Ok(Page {
        items: volumes,
        next: page.next,
    })
}

impl ManagedCatalog {
    #[cfg(test)]
    pub(crate) async fn node_volume_fixture(
        &self,
        ns: Uuid,
        serial: &str,
        pool: Uuid,
    ) -> Vec<Uuid> {
        let tr = self.db.create_trx().unwrap();
        node_volume_page(&tr, ns, serial, pool, None)
            .await
            .unwrap()
            .items
    }

    pub(crate) async fn drive_node_candidates(
        &self,
        route: ActiveLibraryRoute,
        task: &FilesystemNodeTask,
        target: Option<Uuid>,
        new_link: bool,
        after: Option<&[u8]>,
    ) -> Result<Page<VolumePlacement>> {
        let tr = self.db.create_trx()?;
        let serial = &task.library_serial;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        if task_at(&tr, serial, ns, task.request_epoch, task.operation)
            .await?
            .as_ref()
            != Some(task)
        {
            return Err(CatalogError::OwnerFenced);
        }
        require_waiting(&tr, task).await?;
        control::logical_libraries::require_pool_inventory_ready_at(&tr, ns, serial, task.pool)
            .await?;
        let pool = decode_pool(
            task.pool,
            &tr.get(&pool_key(ns, task.pool), false)
                .await?
                .ok_or(CatalogError::Incomplete)?,
        )?;
        let (volumes, next) = if let Some(target) = target {
            (vec![target], None)
        } else {
            let page = node_volume_page(&tr, ns, serial, task.pool, after).await?;
            (page.items, page.next)
        };
        let mut items = Vec::new();
        for volume in volumes {
            let Some(placement) = usable_volume(&tr, task, volume).await? else {
                continue;
            };
            if new_link
                && active_volume::file_count_at(&tr, serial, volume).await? >= pool.file_limit
            {
                continue;
            }
            items.push(placement);
        }
        Ok(Page { items, next })
    }
}
