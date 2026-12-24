//! Shared loaded-volume selection and durable cold recalls.
use super::DriveHandle;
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

pub(in crate::daemon) struct DriveRouting<'a, 'b> {
    pub(in crate::daemon) catalog: &'a ManagedCatalog,
    pub(in crate::daemon) drives: &'a [DriveHandle],
    pub(in crate::daemon) serial: &'b str,
    pub(in crate::daemon) route: ActiveLibraryRoute,
}

struct ReadRecallWaiter<'a, 'b, 'c> {
    routing: &'c DriveRouting<'a, 'b>,
    waiter: Uuid,
    recall: Option<Uuid>,
}

impl Drop for ReadRecallWaiter<'_, '_, '_> {
    fn drop(&mut self) {
        let (Some(recall), Ok(runtime)) = (self.recall, tokio::runtime::Handle::try_current())
        else {
            return;
        };
        let catalog = self.routing.catalog.clone();
        let serial = self.routing.serial.to_owned();
        let route = self.routing.route;
        let waiter = self.waiter;
        runtime.spawn(async move {
            if let Err(error) = catalog
                .release_read_recall_waiter(&serial, route, recall, waiter)
                .await
            {
                log::debug!("冷读 {recall} 等待退出确认失败，由等待记录到期收尾：{error}");
            }
        });
    }
}

impl<'a> DriveRouting<'a, '_> {
    pub(in crate::daemon) async fn loaded_target(
        &self,
        volume: Uuid,
    ) -> Result<Option<(&'a DriveHandle, DriveReadOwner)>, DriveAccessError> {
        let drives: Vec<_> = self
            .drives
            .iter()
            .filter(|drive| drive.library == self.serial)
            .collect();
        let names: Vec<_> = drives.iter().map(|drive| drive.drive.as_str()).collect();
        let owners = self
            .catalog
            .loaded_read_owners(self.serial, self.route, &names)
            .await
            .map_err(DriveAccessError::Catalog)?;
        let mut target = None;
        for (drive, owner) in drives.into_iter().zip(owners) {
            let Some(owner) = owner.filter(|owner| owner.volume == volume) else {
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
        operation: Option<Uuid>,
        timeout: Duration,
    ) -> Result<Option<(&'a DriveHandle, DriveReadOwner, String)>, DriveAccessError> {
        let mut density_mask = 0;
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
            if let Some(found) = page.items.into_iter().find(|(_, barcode)| {
                required_barcode.is_none_or(|required| required == barcode)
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
                    upload: operation,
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
    ) -> Result<(&'a DriveHandle, DriveReadOwner), DriveAccessError> {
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
        let mut read_waiter = ReadRecallWaiter {
            routing: self,
            waiter: id,
            recall: None,
        };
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
                if recall.write.is_none()
                    && let Some(shared) = pending.as_ref().filter(|shared| {
                        shared.write.is_none() && shared.pool == pool && shared.volume == volume
                    })
                {
                    read_waiter.recall = Some(shared.id);
                }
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

impl DriveHandle {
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::StatusCode, routing::get};
    use tokio::{
        io::AsyncWriteExt,
        net::{TcpListener, TcpStream},
    };

    #[tokio::test]
    #[ignore = "需要独立 FDB_TEST_CLUSTER，不访问设备"]
    async fn read_recall_http_disconnect_releases_waiter_before_timeout() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let (serial, route, recall) = catalog.seed_waiting_read_recall_for_test().await;
        let pool = recall.pool;
        let volume = recall.volume;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = {
            let catalog = catalog.clone();
            let serial = serial.clone();
            Router::new().route(
                "/",
                get(move || {
                    let catalog = catalog.clone();
                    let serial = serial.clone();
                    async move {
                        let routing = DriveRouting {
                            catalog: &catalog,
                            serial: &serial,
                            drives: &[],
                            route,
                        };
                        let _ = routing
                            .wait_for_recall(pool, volume, None, Duration::from_secs(600), false)
                            .await;
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                }),
            )
        };
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            while catalog
                .has_read_recall_waiters_for_test(&serial, route, recall.id)
                .await
                != Some(true)
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), async {
            while catalog
                .pending_drive_recall(&serial, route)
                .await
                .unwrap()
                .is_some()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("TCP 断开应在服务端超时与 FDB 租期之前释放召回");
        server.abort();
    }
}
