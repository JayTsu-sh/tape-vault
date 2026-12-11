//! Shared loaded-volume selection and durable cold recalls.
use super::LoadedDriveReader;
use crate::managed_catalog::{
    ActiveLibraryRoute, CatalogError, DriveReadOwner, ManagedCatalog, RecallRequest, WriteRecall,
};
use std::time::Duration;
use uuid::Uuid;

#[derive(Debug)]
pub(in crate::daemon) enum DriveAccessError {
    Catalog(CatalogError),
    Unavailable(String),
}

pub(in crate::daemon) struct DriveReadRouting<'a, 'b> {
    pub(in crate::daemon) catalog: &'a ManagedCatalog,
    pub(in crate::daemon) drives: &'a [LoadedDriveReader],
    pub(in crate::daemon) serial: &'b str,
    pub(in crate::daemon) route: ActiveLibraryRoute,
}

impl<'a> DriveReadRouting<'a, '_> {
    pub(in crate::daemon) async fn loaded_target(
        &self,
        volume: Uuid,
    ) -> Result<Option<(&'a LoadedDriveReader, DriveReadOwner)>, DriveAccessError> {
        let mut target = None;
        for drive in self
            .drives
            .iter()
            .filter(|drive| drive.library == self.serial)
        {
            let Some(owner) = self
                .catalog
                .active_drive_read_owner(self.serial, self.route, &drive.drive)
                .await
                .map_err(DriveAccessError::Catalog)?
                .filter(|owner| owner.volume == volume)
            else {
                continue;
            };
            if target.replace((drive, owner)).is_some() {
                return Err(DriveAccessError::Unavailable(
                    "目标卷出现多台驱动器绑定".into(),
                ));
            }
        }
        Ok(target)
    }

    pub(in crate::daemon) async fn recall_write_volume(
        &self,
        pool: &crate::managed_catalog::PoolRecord,
        avoid_node: Option<u8>,
        required_barcode: Option<&str>,
        timeout: Duration,
    ) -> Result<Option<(&'a LoadedDriveReader, DriveReadOwner, String)>, DriveAccessError> {
        let mut density_mask = 0;
        let mut loaded = std::collections::BTreeSet::new();
        for drive in self
            .drives
            .iter()
            .filter(|drive| drive.library == self.serial)
        {
            if let Some(idle) = self
                .catalog
                .write_recall_drive(self.serial, self.route, &drive.drive, pool.id, false)
                .await
                .map_err(DriveAccessError::Catalog)?
                && Some(idle.claim.node) != avoid_node
            {
                density_mask |= idle.densities;
            }
            if let Some(owner) = self
                .catalog
                .active_drive_read_owner(self.serial, self.route, &drive.drive)
                .await
                .map_err(DriveAccessError::Catalog)?
            {
                loaded.insert(owner.volume);
            }
        }
        if density_mask == 0 {
            return Ok(None);
        }
        let mut after = None;
        let (volume, barcode) = loop {
            let page = self
                .catalog
                .appendable_pool_volumes(self.serial, self.route, pool, after.as_deref(), None)
                .await
                .map_err(DriveAccessError::Catalog)?;
            if let Some(found) = page.items.into_iter().find(|(volume, barcode)| {
                !loaded.contains(volume)
                    && required_barcode.is_none_or(|required| required == barcode)
                    && crate::daemon::scheduling::barcode_density(barcode)
                        .is_some_and(|density| density_mask & super::recall_density(density) != 0)
            }) {
                break found;
            }
            after = page.next;
            if after.is_none() {
                return Ok(None);
            }
        };
        let (drive, owner) = self
            .wait_for_recall(
                pool.id,
                volume,
                Some(WriteRecall {
                    avoid_node,
                    resume: None,
                    member: None,
                    node_epoch: None,
                    rotate_writer: false,
                }),
                timeout,
                true,
            )
            .await?;
        Ok((Some(owner.claim.node) != avoid_node).then_some((drive, owner, barcode)))
    }

    pub(in crate::daemon) async fn wait_for_recall(
        &self,
        pool: Uuid,
        volume: Uuid,
        write: Option<WriteRecall>,
        timeout: Duration,
        allow_write_yield: bool,
    ) -> Result<(&'a LoadedDriveReader, DriveReadOwner), DriveAccessError> {
        let drives: Vec<_> = self
            .drives
            .iter()
            .filter(|drive| drive.library == self.serial)
            .map(|drive| drive.drive.as_str())
            .collect();
        let id = Uuid::new_v4();
        let yield_after = (write.is_none() && allow_write_yield)
            .then_some((timeout / 2).min(Duration::from_secs(5)))
            .filter(|delay| delay.as_millis() != 0 && delay.as_millis() < timeout.as_millis());
        let recall = RecallRequest {
            id,
            pool,
            volume,
            timeout,
            yield_after,
            write,
        };
        let mut pending = None;
        let result = tokio::time::timeout(timeout, async {
            loop {
                if let Some(target) = self.loaded_target(volume).await? {
                    return Ok(target);
                }
                pending = self
                    .catalog
                    .request_drive_recall(self.serial, self.route, &recall, &drives)
                    .await
                    .map_err(DriveAccessError::Catalog)?;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        match result {
            Ok(result) => result,
            Err(_) => {
                let Some(original) = pending else {
                    return Err(DriveAccessError::Unavailable("冷读正在等待可用设备".into()));
                };
                if original.id == id {
                    // Only an unissued recall can be cancelled at this boundary.
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        self.catalog
                            .cancel_unstarted_recall(self.serial, self.route, id),
                    )
                    .await;
                }
                let phase = match original.phase.state() {
                    "unconfirmed" => "结果未确认",
                    "recovering" => "驱动器正在核验",
                    _ => "正在等待可用设备",
                };
                Err(DriveAccessError::Unavailable(format!(
                    "冷读操作 {} {phase}",
                    original.id
                )))
            }
        }
    }
}

impl LoadedDriveReader {
    pub(in crate::daemon) fn ready_node(
        &self,
        owner: &DriveReadOwner,
    ) -> Result<u64, DriveAccessError> {
        let status = self
            .context
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if status.shutting_down
            || status.catalog_pending
            || !status.executor_ready
            || status.executor.as_ref().is_none_or(|e| {
                !e.fenced || e.node != u64::from(owner.claim.node) || e.round != owner.claim.round
            })
        {
            return Err(DriveAccessError::Unavailable(
                "目标驱动器 owner 正在恢复".into(),
            ));
        }
        Ok(status.id)
    }
}
