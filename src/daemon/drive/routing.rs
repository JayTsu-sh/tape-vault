//! Shared loaded-volume selection and durable cold recalls.
use super::DriveHandle;
use crate::managed_catalog::{
    ActiveLibraryRoute, CatalogError, DriveReadOwner, ManagedCatalog, RecallRequest, WriteRecall,
};
use std::time::Duration;
use uuid::Uuid;

const RECALL_POLL_INTERVAL: Duration = Duration::from_millis(100);
const RECALL_WATCH_INTERVAL: Duration = Duration::from_secs(1);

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
    pool: Uuid,
    volume: Uuid,
    recall: Option<Uuid>,
}

impl Drop for ReadRecallWaiter<'_, '_, '_> {
    fn drop(&mut self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let catalog = self.routing.catalog.clone();
        let serial = self.routing.serial.to_owned();
        let route = self.routing.route;
        let waiter = self.waiter;
        let scope = (self.pool, self.volume);
        let recall = self.recall;
        runtime.spawn(async move {
            if let Err(error) = catalog
                .release_read_waiter(&serial, route, waiter, Some(scope), recall)
                .await
            {
                log::debug!("冷读等待者 {waiter} 退出确认失败，由等待记录到期收尾：{error}");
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
        required_bytes: u64,
        timeout: Duration,
    ) -> Result<Option<(&'a DriveHandle, DriveReadOwner, String)>, DriveAccessError> {
        let mut idle_densities = 0;
        let mut rotation_densities = 0;
        for drive in self
            .drives
            .iter()
            .filter(|drive| drive.library == self.serial)
        {
            if let Some(candidate) = self
                .catalog
                .write_capacity_recall_drive(
                    self.serial,
                    self.route,
                    &drive.drive,
                    pool.id,
                    required_bytes,
                )
                .await
                .map_err(DriveAccessError::Catalog)?
                && Some(candidate.claim.node) != avoid_node
            {
                if candidate.loaded_volume.is_none() {
                    idle_densities |= candidate.densities;
                } else {
                    rotation_densities |= candidate.densities;
                }
            }
        }
        if idle_densities == 0 && rotation_densities == 0 {
            return Ok(None);
        }
        let mut after = None;
        let mut rotation = None;
        let (volume, barcode) = 'selection: loop {
            let page = self
                .catalog
                .appendable_pool_volumes(
                    self.serial,
                    self.route,
                    pool,
                    after.as_deref(),
                    None,
                    required_bytes,
                )
                .await
                .map_err(DriveAccessError::Catalog)?;
            for (volume, barcode) in page.items {
                if required_barcode.is_some_and(|required| required != barcode) {
                    continue;
                }
                let Some(density) =
                    crate::daemon::scheduling::barcode_density(&barcode).map(super::recall_density)
                else {
                    continue;
                };
                if idle_densities & density != 0 {
                    break 'selection (volume, barcode);
                }
                if rotation_densities & density != 0 && rotation.is_none() {
                    if idle_densities == 0 {
                        break 'selection (volume, barcode);
                    }
                    rotation = Some((volume, barcode));
                }
            }
            after = page.next;
            if after.is_none() {
                match rotation {
                    Some(found) => break found,
                    None => return Ok(None),
                }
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
                    rotate_writer: true,
                    capacity_required: Some(required_bytes),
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
        let mut read_waiter = recall.write.is_none().then(|| ReadRecallWaiter {
            routing: self,
            waiter: id,
            pool,
            volume,
            recall: None,
        });
        let result = tokio::time::timeout(timeout, async {
            let mut watch_enabled = true;
            loop {
                if let Some(target) = self.loaded_target(volume).await? {
                    return Ok(target);
                }
                pending = self
                    .catalog
                    .poll_drive_recall(
                        self.serial,
                        self.route,
                        &recall,
                        &drives,
                        read_waiter.as_ref().and_then(|waiter| waiter.recall),
                    )
                    .await
                    .map_err(DriveAccessError::Catalog)?;
                if let Some(waiter) = &mut read_waiter
                    && let Some(shared) = pending.as_ref().filter(|shared| {
                        shared.write.is_none() && shared.pool == pool && shared.volume == volume
                    })
                {
                    waiter.recall = Some(shared.id);
                }
                let next_poll = tokio::time::Instant::now() + RECALL_POLL_INTERVAL;
                if let Some(original) = pending
                    .as_ref()
                    .filter(|original| watch_enabled && original.matches_read_movement(&recall))
                {
                    let subscription = self.catalog.subscribe_read_recall_movement(
                        self.serial,
                        self.route,
                        original,
                    );
                    let error = match tokio::time::timeout_at(next_poll, subscription).await {
                        Ok(Ok(Some(watch))) => {
                            match tokio::time::timeout(RECALL_WATCH_INTERVAL, watch).await {
                                Ok(Ok(())) => {
                                    log::debug!(
                                        "原召回机械状态变化，重新查询已装载卷 operation={}",
                                        original.id
                                    );
                                    continue;
                                }
                                Err(_) => continue,
                                Ok(Err(error)) => format!("等待通知失败：{error}"),
                            }
                        }
                        Ok(Ok(None)) => continue,
                        Ok(Err(error)) => format!("建立订阅失败：{error}"),
                        Err(_) => "建立订阅超时".to_owned(),
                    };
                    // An unavailable watch must not repeat an extra transaction
                    // on every poll or extend the normal polling interval.
                    watch_enabled = false;
                    log::debug!("冷读恢复召回轮询 operation={}: {error}", original.id);
                }
                tokio::time::sleep_until(next_poll).await;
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
    use axum::{Router, extract::Path, http::StatusCode, routing::get};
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
        let queued_volume = Uuid::new_v4();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = {
            let catalog = catalog.clone();
            let serial = serial.clone();
            Router::new().route(
                "/{volume}",
                get(move |Path(volume): Path<String>| {
                    let catalog = catalog.clone();
                    let serial = serial.clone();
                    async move {
                        let volume = Uuid::parse_str(&volume).unwrap();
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
            .write_all(format!("GET /{volume} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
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
        let mut queued = TcpStream::connect(addr).await.unwrap();
        queued
            .write_all(
                format!("GET /{queued_volume} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes(),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !catalog
                .has_queued_read_turn_for_test(&serial, route, pool, queued_volume)
                .await
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        drop(queued);
        tokio::time::timeout(Duration::from_secs(5), async {
            while catalog
                .has_queued_read_turn_for_test(&serial, route, pool, queued_volume)
                .await
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("TCP 断开应在租期之前释放排队记录");
        assert_eq!(
            catalog.pending_drive_recall(&serial, route).await.unwrap(),
            Some(recall)
        );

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
