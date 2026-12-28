//! A read recall can outlive its HTTP task and be shared across ingress nodes.
//! Keep waiters separate from the physical checkpoint and expire them in FDB
//! versions so recovery does not depend on an ingress node's clock.
use super::*;

const LEASE_VERSIONS: i64 = 15_000_000;
const RENEW_WITHIN: i64 = 5_000_000;

pub(super) struct ReadWaiters(Vec<u8>);

impl ReadWaiters {
    pub(super) fn new(ns: Uuid, serial: &str, recall: Uuid) -> Self {
        let mut key = [PREFIX, b"drive-recall-read-waiters/1/", ns.as_bytes()].concat();
        append_component(&mut key, serial.as_bytes());
        key.extend_from_slice(recall.as_bytes());
        Self(key)
    }

    pub(super) fn queued(ns: Uuid, serial: &str, pool: Uuid, volume: Uuid) -> Self {
        let mut key = [PREFIX, b"drive-recall-queued-waiters/1/", ns.as_bytes()].concat();
        append_component(&mut key, serial.as_bytes());
        key.extend_from_slice(pool.as_bytes());
        key.extend_from_slice(volume.as_bytes());
        Self(key)
    }

    pub(super) fn exits(ns: Uuid, serial: &str) -> Self {
        let mut key = [PREFIX, b"drive-recall-read-exits/1/", ns.as_bytes()].concat();
        append_component(&mut key, serial.as_bytes());
        Self(key)
    }

    pub(super) async fn require_open(&self, tr: &Transaction, waiter: Uuid) -> Result<()> {
        // A normal point read makes an in-flight registration conflict with exit.
        if let Some(expires) = self.expiration(tr, &self.waiter(waiter)).await?
            && expires > tr.get_read_version().await?
        {
            return Err(CatalogError::Invalid("冷读请求已退出"));
        }
        Ok(())
    }

    pub(super) async fn record_exit(&self, tr: &Transaction, waiter: Uuid) -> Result<()> {
        self.prune_expired(tr).await?;
        self.renew_lease(tr, waiter, tr.get_read_version().await?)
            .await?;
        Ok(())
    }

    pub(super) fn track(&self, tr: &Transaction) {
        tr.set(&self.0, b"");
    }

    // None means an older recall, created without waiter tracking.
    pub(super) async fn has_live(&self, tr: &Transaction) -> Result<Option<bool>> {
        if tr.get(&self.0, false).await?.is_none() {
            return Ok(None);
        }
        let now = tr.get_read_version().await?;
        let prefix = [&self.0[..], b"e"].concat();
        let first = [&prefix[..], &now.saturating_add(1).to_be_bytes()].concat();
        let end = prefix_end(&prefix);
        let options = foundationdb::RangeOption {
            limit: Some(1),
            ..foundationdb::RangeOption::from((first.as_slice(), end.as_slice()))
        };
        Ok(Some(!tr.get_range(&options, 1, false).await?.is_empty()))
    }

    pub(super) async fn renew(&self, tr: &Transaction, waiter: Uuid) -> Result<()> {
        if tr.get(&self.0, false).await?.is_none() {
            return Ok(());
        }
        self.renew_lease(tr, waiter, tr.get_read_version().await?)
            .await
            .map(|_| ())
    }

    pub(super) async fn enroll(&self, tr: &Transaction, waiter: Uuid, now: i64) -> Result<i64> {
        if tr.get(&self.0, false).await?.is_none() {
            self.track(tr);
        }
        self.prune_expired(tr).await?;
        self.renew_lease(tr, waiter, now).await
    }

    async fn renew_lease(&self, tr: &Transaction, waiter: Uuid, now: i64) -> Result<i64> {
        let key = self.waiter(waiter);
        if let Some(expires) = self.expiration(tr, &key).await? {
            if expires > now.saturating_add(RENEW_WITHIN) {
                return Ok(expires);
            }
            tr.clear(&self.lease(waiter, expires));
        }
        let expires = now.saturating_add(LEASE_VERSIONS);
        tr.set(&key, &expires.to_be_bytes());
        tr.set(&self.lease(waiter, expires), b"");
        Ok(expires)
    }

    pub(super) async fn prune_expired(&self, tr: &Transaction) -> Result<()> {
        let now = tr.get_read_version().await?;
        let prefix = [&self.0[..], b"e"].concat();
        let end = [&prefix[..], &now.saturating_add(1).to_be_bytes()].concat();
        let options = foundationdb::RangeOption {
            limit: Some(32),
            ..foundationdb::RangeOption::from((prefix.as_slice(), end.as_slice()))
        };
        let expired: Vec<_> = tr
            .get_range(&options, 1, false)
            .await?
            .iter()
            .map(|row| row.key().to_vec())
            .collect();
        for lease in expired {
            let suffix = lease.strip_prefix(prefix.as_slice()).ok_or_else(invalid)?;
            let (version, waiter) = suffix.split_first_chunk::<8>().ok_or_else(invalid)?;
            let waiter = Uuid::from_slice(waiter).map_err(|_| invalid())?;
            let key = self.waiter(waiter);
            if self.expiration(tr, &key).await? == Some(i64::from_be_bytes(*version)) {
                tr.clear(&key);
            }
            tr.clear(&lease);
        }
        Ok(())
    }

    pub(super) async fn remove(&self, tr: &Transaction, waiter: Uuid) -> Result<bool> {
        let key = self.waiter(waiter);
        let Some(expires) = self.expiration(tr, &key).await? else {
            return Ok(false);
        };
        tr.clear(&self.lease(waiter, expires));
        tr.clear(&key);
        Ok(true)
    }

    pub(super) fn clear(&self, tr: &Transaction) {
        tr.clear_range(&self.0, &prefix_end(&self.0));
    }

    fn waiter(&self, waiter: Uuid) -> Vec<u8> {
        [&self.0[..], b"w", waiter.as_bytes()].concat()
    }

    fn lease(&self, waiter: Uuid, expires: i64) -> Vec<u8> {
        [&self.0[..], b"e", &expires.to_be_bytes(), waiter.as_bytes()].concat()
    }

    async fn expiration(&self, tr: &Transaction, key: &[u8]) -> Result<Option<i64>> {
        tr.get(key, false)
            .await?
            .map(|raw| {
                raw.as_ref()
                    .try_into()
                    .map(i64::from_be_bytes)
                    .map_err(|_| invalid())
            })
            .transpose()
    }
}

#[cfg(test)]
impl ManagedCatalog {
    pub(crate) async fn seed_waiting_read_recall_for_test(
        &self,
    ) -> (String, ActiveLibraryRoute, DriveRecall) {
        let ns = Uuid::new_v4();
        let serial = format!("READ-{ns}");
        let route = self
            .init_test_physical_drive_route(&serial, ns, "D1")
            .await
            .unwrap();
        let recall = DriveRecall {
            id: Uuid::new_v4(),
            volume: Uuid::new_v4(),
            pool: Uuid::new_v4(),
            barcode: "TEST02L8".into(),
            expires_unix_ms: None,
            phase: RecallPhase::Waiting,
            yield_after_unix_ms: None,
            timing: Some(RecallTiming {
                timeout_ms: 600_000,
                yield_after_ms: None,
                writer_yield_ready: false,
            }),
            write: None,
            admitted_step: None,
            unload_rejection: None,
        };

        let tr = self.db.create_trx().unwrap();
        write(&tr, &recall_key(ns, &serial), &recall).unwrap();
        ReadWaiters::new(ns, &serial, recall.id).track(&tr);
        tr.commit().await.unwrap();
        (serial, route, recall)
    }

    pub(crate) async fn has_queued_read_turn_for_test(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        pool: Uuid,
        volume: Uuid,
    ) -> bool {
        turns::contains(
            &self.db.create_trx().unwrap(),
            route.route.namespace,
            serial,
            pool,
            volume,
        )
        .await
        .unwrap()
    }

    pub(crate) async fn has_read_recall_waiters_for_test(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        id: Uuid,
    ) -> Option<bool> {
        let tr = self.db.create_trx().unwrap();
        ReadWaiters::new(route.route.namespace, serial, id)
            .has_live(&tr)
            .await
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "需要独立 FDB_TEST_CLUSTER，不访问设备"]
    async fn read_exit_conflicts_with_late_queue_registration() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let (serial, route, active) = catalog.seed_waiting_read_recall_for_test().await;
        let ns = route.route.namespace;
        let request = RecallRequest {
            id: Uuid::new_v4(),
            pool: active.pool,
            volume: Uuid::new_v4(),
            timeout: Duration::from_secs(600),
            yield_after: None,
            write: None,
        };
        // Freeze registration after reading the request's exit record, before commit.
        let registration = catalog.db.create_trx().unwrap();
        ReadWaiters::exits(ns, &serial)
            .require_open(&registration, request.id)
            .await
            .unwrap();
        turns::wait(&registration, ns, &serial, &request)
            .await
            .unwrap();
        catalog
            .release_read_waiter(
                &serial,
                route,
                request.id,
                Some((request.pool, request.volume)),
                None,
            )
            .await
            .unwrap();
        assert!(
            registration.commit().await.is_err(),
            "a canceled waiter must not commit"
        );
        assert!(
            !turns::contains(
                &catalog.db.create_trx().unwrap(),
                ns,
                &serial,
                request.pool,
                request.volume
            )
            .await
            .unwrap()
        );

        let error = catalog
            .request_drive_recall(&serial, route, &request, &[])
            .await
            .unwrap_err();
        assert!(matches!(
            error.domain(),
            CatalogError::Invalid("冷读请求已退出")
        ));
        let fresh = RecallRequest {
            id: Uuid::new_v4(),
            ..request
        };
        assert_eq!(
            catalog
                .request_drive_recall(&serial, route, &fresh, &[])
                .await
                .unwrap(),
            Some(active)
        );
        assert!(
            turns::contains(
                &catalog.db.create_trx().unwrap(),
                ns,
                &serial,
                fresh.pool,
                fresh.volume
            )
            .await
            .unwrap()
        );
    }

    #[tokio::test]
    #[ignore = "需要独立 FDB_TEST_CLUSTER，不访问设备"]
    async fn read_exit_finds_committed_waiter_without_recall_reply() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let (serial, route, active) = catalog.seed_waiting_read_recall_for_test().await;
        let request = RecallRequest {
            id: Uuid::new_v4(),
            pool: active.pool,
            volume: active.volume,
            timeout: Duration::from_secs(600),
            yield_after: None,
            write: None,
        };
        let scope = Some((request.pool, request.volume));
        let second = RecallRequest {
            id: Uuid::new_v4(),
            write: None,
            ..request
        };
        for reader in [&request, &second] {
            assert_eq!(
                catalog
                    .request_drive_recall(&serial, route, reader, &[])
                    .await
                    .unwrap()
                    .as_ref(),
                Some(&active)
            );
        }
        // Model a committed registration whose reply was never observed by the ingress.
        // A late exit from another request sharing the same volume must leave both intact.
        catalog
            .release_read_waiter(&serial, route, Uuid::new_v4(), scope, None)
            .await
            .unwrap();
        catalog
            .release_read_waiter(&serial, route, request.id, scope, None)
            .await
            .unwrap();
        assert_eq!(
            catalog
                .pending_drive_recall(&serial, route)
                .await
                .unwrap()
                .as_ref(),
            Some(&active)
        );
        catalog
            .release_read_waiter(&serial, route, second.id, scope, None)
            .await
            .unwrap();
        assert!(
            catalog
                .pending_drive_recall(&serial, route)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    #[ignore = "需要独立 FDB_TEST_CLUSTER，不访问设备"]
    async fn read_recall_poll_observes_its_previous_turn_rejection() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let (serial, route, recall) = catalog.seed_waiting_read_recall_for_test().await;
        let ns = route.route.namespace;
        let request = RecallRequest {
            id: Uuid::new_v4(),
            pool: recall.pool,
            volume: recall.volume,
            timeout: Duration::from_secs(600),
            yield_after: None,
            write: None,
        };
        let observed = catalog
            .request_drive_recall(&serial, route, &request, &[])
            .await
            .unwrap()
            .unwrap();
        assert_ne!(observed.id, request.id);

        // Preserve the receipt under the admitted turn's key after settling it.
        let mut rejected = observed.clone();
        rejected.unload_rejection = Some(RecallRejection {
            inventory: None,
            status: 2,
            sense: vec![0x72, 5, 0x53, 2, 0, 0, 0, 0],
        });
        let tr = catalog.db.create_trx().unwrap();
        write(&tr, &rejected.rejection_key(ns, &serial), &rejected).unwrap();
        clear_recall(&tr, ns, &serial, &observed);
        tr.commit().await.unwrap();

        let err = catalog
            .poll_drive_recall(&serial, route, &request, &[], Some(observed.id))
            .await
            .unwrap_err();
        assert!(err.recall_rejected(), "{err}");
        assert!(
            catalog
                .pending_drive_recall(&serial, route)
                .await
                .unwrap()
                .is_none()
        );
        // A different GET must still reach normal scheduling.
        let fresh = RecallRequest {
            id: Uuid::new_v4(),
            ..request
        };
        let err = catalog
            .request_drive_recall(&serial, route, &fresh, &[])
            .await
            .unwrap_err();
        assert!(matches!(err.domain(), CatalogError::Incomplete), "{err}");
    }

    #[tokio::test]
    #[ignore = "需要独立 FDB_TEST_CLUSTER，不访问设备"]
    async fn read_recall_last_waiter_releases_only_unissued_recall() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let (serial, route, mut recall) = catalog.seed_waiting_read_recall_for_test().await;
        let ns = route.route.namespace;
        let first = recall.id;
        let second = Uuid::new_v4();
        let claim = DeviceClaim {
            node: 1,
            round: 100,
        };
        let tr = catalog.db.create_trx().unwrap();
        let waiters = ReadWaiters::new(ns, &serial, recall.id);
        waiters.renew(&tr, first).await.unwrap();
        tr.commit().await.unwrap();

        let follow = RecallRequest {
            id: second,
            volume: recall.volume,
            pool: recall.pool,
            timeout: Duration::from_secs(600),
            yield_after: None,
            write: None,
        };
        assert_eq!(
            catalog
                .request_drive_recall(&serial, route, &follow, &[])
                .await
                .unwrap(),
            Some(recall.clone())
        );
        catalog
            .release_read_recall_waiter(&serial, route, recall.id, first)
            .await
            .unwrap();
        catalog
            .cancel_unstarted_recall(&serial, route, first)
            .await
            .unwrap();
        assert_eq!(
            catalog.pending_drive_recall(&serial, route).await.unwrap(),
            Some(recall.clone())
        );
        catalog
            .release_read_recall_waiter(&serial, route, recall.id, second)
            .await
            .unwrap();
        assert!(
            catalog
                .pending_drive_recall(&serial, route)
                .await
                .unwrap()
                .is_none()
        );

        // A dead ingress may have no destructor. Expire only its own row.
        recall.id = Uuid::new_v4();
        let waiters = ReadWaiters::new(ns, &serial, recall.id);
        let tr = catalog.db.create_trx().unwrap();
        write(&tr, &recall_key(ns, &serial), &recall).unwrap();
        write(
            &tr,
            &changer_key(ns, &serial),
            &Changer {
                claim,
                previous: None,
                ready: true,
            },
        )
        .unwrap();
        waiters.track(&tr);
        let expired = tr.get_read_version().await.unwrap() - 1;
        tr.set(&waiters.waiter(first), &expired.to_be_bytes());
        tr.set(&waiters.lease(first, expired), b"");
        tr.commit().await.unwrap();
        assert!(
            catalog
                .update_drive_recall_wait(&serial, route, claim, recall.clone(), Duration::ZERO,)
                .await
                .unwrap()
                .is_none()
        );

        // Competing disconnect and MOVE admission use the same recall key.
        recall.id = Uuid::new_v4();
        let moved = RecallPhase::Moving {
            plan: RecallPlan {
                drive: "D1".into(),
                claim,
                density: 1,
                source: 10,
                destination: 1,
                eviction: None,
                eviction_only: false,
            },
            changer: claim,
        };
        let tr = catalog.db.create_trx().unwrap();
        write(&tr, &recall_key(ns, &serial), &recall).unwrap();
        let waiters = ReadWaiters::new(ns, &serial, recall.id);
        waiters.track(&tr);
        waiters.renew(&tr, first).await.unwrap();
        tr.commit().await.unwrap();

        // Capture the same durable key read by command admission, then let
        // the disconnect commit first. A stale admission cannot commit.
        let admission = catalog.db.create_trx().unwrap();
        assert_eq!(
            pending(&admission, ns, &serial).await.unwrap(),
            Some(recall.clone())
        );
        let mut admitted = recall.clone();
        admitted.phase = moved;
        admitted.admitted_step = Some(Uuid::new_v4());
        write(&admission, &recall_key(ns, &serial), &admitted).unwrap();
        catalog
            .release_read_recall_waiter(&serial, route, recall.id, first)
            .await
            .unwrap();
        assert!(admission.commit().await.is_err());
        assert!(
            catalog
                .pending_drive_recall(&serial, route)
                .await
                .unwrap()
                .is_none()
        );

        // A scheduling timeout can yield even with an active reader, but
        // must conflict with a command admitted against exactly that turn.
        recall.id = Uuid::new_v4();
        let tr = catalog.db.create_trx().unwrap();
        write(&tr, &recall_key(ns, &serial), &recall).unwrap();
        let waiters = ReadWaiters::new(ns, &serial, recall.id);
        waiters.track(&tr);
        waiters.renew(&tr, first).await.unwrap();
        tr.commit().await.unwrap();
        let admission = catalog.db.create_trx().unwrap();
        assert_eq!(
            pending(&admission, ns, &serial).await.unwrap(),
            Some(recall.clone())
        );
        admitted.id = recall.id;
        write(&admission, &recall_key(ns, &serial), &admitted).unwrap();
        assert!(
            catalog
                .update_drive_recall_wait(
                    &serial,
                    route,
                    claim,
                    recall.clone(),
                    Duration::from_secs(601),
                )
                .await
                .unwrap()
                .is_none()
        );
        assert!(admission.commit().await.is_err());

        // Conversely, the last waiter must preserve already-admitted MOVE.
        recall = admitted;
        recall.id = Uuid::new_v4();
        let tr = catalog.db.create_trx().unwrap();
        write(&tr, &recall_key(ns, &serial), &recall).unwrap();
        let waiters = ReadWaiters::new(ns, &serial, recall.id);
        waiters.track(&tr);
        waiters.renew(&tr, first).await.unwrap();
        tr.commit().await.unwrap();
        assert_eq!(
            catalog
                .update_drive_recall_wait(
                    &serial,
                    route,
                    claim,
                    recall.clone(),
                    Duration::from_secs(601),
                )
                .await
                .unwrap(),
            Some(recall.clone())
        );
        catalog
            .release_read_recall_waiter(&serial, route, recall.id, first)
            .await
            .unwrap();
        assert_eq!(
            catalog.pending_drive_recall(&serial, route).await.unwrap(),
            Some(recall)
        );
    }
}
