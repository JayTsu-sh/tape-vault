//! Bounded next turns for competing cold reads. Only the original recall
//! record grants a physical step. These tickets have no device authority.
use super::*;

const MAX_TURNS: usize = 64;
const LEASE_VERSIONS: i64 = 15_000_000;

#[derive(Clone, Default, Deserialize, PartialEq, Serialize)]
struct Turns {
    reads: Vec<Turn>,
    move_turn: Option<MoveTurn>,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
struct Turn {
    pool: Uuid,
    volume: Uuid,
    expires: i64,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
struct MoveTurn {
    epoch: u64,
    operation: Uuid,
    expires: i64,
}

impl Turn {
    fn matches(&self, request: &RecallRequest) -> bool {
        (self.pool, self.volume) == (request.pool, request.volume)
    }
}

fn key(ns: Uuid, serial: &str) -> Vec<u8> {
    [
        PREFIX,
        b"drive-recall-turns/1/",
        ns.as_bytes(),
        serial.as_bytes(),
    ]
    .concat()
}

impl Turns {
    fn prune(&mut self, tr: &Transaction, ns: Uuid, serial: &str, now: i64) {
        self.reads.retain(|turn| {
            if turn.expires <= now {
                ReadWaiters::queued(ns, serial, turn.pool, turn.volume).clear(tr);
                false
            } else {
                true
            }
        });
        if self
            .move_turn
            .as_ref()
            .is_some_and(|turn| turn.expires <= now)
        {
            self.move_turn = None;
        }
    }

    async fn enqueue(
        &mut self,
        tr: &Transaction,
        ns: Uuid,
        serial: &str,
        request: &RecallRequest,
        now: i64,
    ) -> Result<()> {
        if request.write.is_some() {
            return Ok(());
        }
        let index = self.reads.iter().position(|turn| turn.matches(request));
        if index.is_none() && self.reads.len() >= MAX_TURNS {
            return Ok(());
        }
        let expires = ReadWaiters::queued(ns, serial, request.pool, request.volume)
            .enroll(tr, request.id, now)
            .await?;
        if let Some(index) = index {
            self.reads[index].expires = self.reads[index].expires.max(expires);
        } else {
            self.reads.push(Turn {
                pool: request.pool,
                volume: request.volume,
                expires,
            });
        }
        Ok(())
    }

    fn save_if_changed(&self, before: &Self, tr: &Transaction, key: &[u8]) -> Result<()> {
        if self == before {
            return Ok(());
        }
        self.save(tr, key)
    }

    fn save(&self, tr: &Transaction, key: &[u8]) -> Result<()> {
        if self.reads.is_empty() && self.move_turn.is_none() {
            tr.clear(key);
            Ok(())
        } else {
            write(tr, key, self)
        }
    }
}

pub(super) async fn wait(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &RecallRequest,
) -> Result<()> {
    let key = key(ns, serial);
    let mut turns = load::<Turns>(tr, &key).await?.unwrap_or_default();
    let now = tr.get_read_version().await?;
    let before = turns.clone();
    turns.prune(tr, ns, serial, now);
    turns.enqueue(tr, ns, serial, request, now).await?;
    turns.save_if_changed(&before, tr, &key)
}

pub(super) async fn may_start(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &RecallRequest,
) -> Result<bool> {
    let key = key(ns, serial);
    let Some(mut turns) = load::<Turns>(tr, &key).await? else {
        return Ok(true);
    };
    let now = tr.get_read_version().await?;
    let before = turns.clone();
    turns.prune(tr, ns, serial, now);
    if let Some(turn) = &turns.move_turn {
        if control::management::moves::move_still_queued(tr, ns, serial, turn.epoch, turn.operation)
            .await?
        {
            turns.enqueue(tr, ns, serial, request, now).await?;
            return turns.save_if_changed(&before, tr, &key).map(|_| false);
        }
        turns.move_turn = None;
    }
    if request.write.is_none()
        && turns
            .reads
            .first()
            .is_some_and(|head| !head.matches(request))
    {
        turns.enqueue(tr, ns, serial, request, now).await?;
        turns.save_if_changed(&before, tr, &key)?;
        return Ok(false);
    }
    turns.save_if_changed(&before, tr, &key)?;
    Ok(true)
}

pub(super) async fn started(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &RecallRequest,
) -> Result<()> {
    if request.write.is_some() {
        return Ok(());
    }
    let key = key(ns, serial);
    if let Some(mut turns) = load::<Turns>(tr, &key).await? {
        let before = turns.clone();
        turns.reads.retain(|turn| !turn.matches(request));
        ReadWaiters::queued(ns, serial, request.pool, request.volume).clear(tr);
        turns.save_if_changed(&before, tr, &key)?;
    }
    Ok(())
}

pub(super) async fn release(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    pool: Uuid,
    volume: Uuid,
    waiter: Uuid,
) -> Result<()> {
    let key = key(ns, serial);
    let Some(mut turns) = load::<Turns>(tr, &key).await? else {
        return Ok(());
    };
    let Some(index) = turns
        .reads
        .iter()
        .position(|turn| (turn.pool, turn.volume) == (pool, volume))
    else {
        return Ok(());
    };
    let waiters = ReadWaiters::queued(ns, serial, pool, volume);
    waiters.remove(tr, waiter).await?;
    if waiters.has_live(tr).await? == Some(false) {
        turns.reads.remove(index);
        waiters.clear(tr);
        turns.save(tr, &key)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "需要独立 FDB_TEST_CLUSTER，不访问设备"]
    async fn queued_turn_releases_only_when_last_waiter_exits() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let (serial, route, active) = catalog.seed_waiting_read_recall_for_test().await;
        let ns = route.route.namespace;
        let request = |volume| RecallRequest {
            id: Uuid::new_v4(),
            pool: active.pool,
            volume,
            timeout: Duration::from_secs(600),
            yield_after: None,
            write: None,
        };
        let first = request(Uuid::new_v4());
        let second = request(first.volume);
        let next = request(Uuid::new_v4());
        for reader in [&first, &second, &next] {
            let pending = catalog
                .request_drive_recall(&serial, route, reader, &[])
                .await
                .unwrap();
            assert_eq!(pending.as_ref(), Some(&active));
        }
        let scope = Some((first.pool, first.volume));
        catalog
            .release_read_waiter(&serial, route, first.id, scope, None)
            .await
            .unwrap();
        let tr = catalog.db.create_trx().unwrap();
        assert!(!may_start(&tr, ns, &serial, &next).await.unwrap());
        tr.commit().await.unwrap();
        catalog
            .release_read_waiter(&serial, route, second.id, scope, None)
            .await
            .unwrap();
        let tr = catalog.db.create_trx().unwrap();
        assert!(may_start(&tr, ns, &serial, &next).await.unwrap());
        assert_eq!(pending(&tr, ns, &serial).await.unwrap(), Some(active));
    }
}

#[cfg(test)]
pub(super) async fn contains(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    pool: Uuid,
    volume: Uuid,
) -> Result<bool> {
    Ok(load::<Turns>(tr, &key(ns, serial))
        .await?
        .is_some_and(|turns| {
            turns
                .reads
                .iter()
                .any(|turn| (turn.pool, turn.volume) == (pool, volume))
        }))
}

pub(super) async fn yield_to_move(tr: &Transaction, ns: Uuid, serial: &str) -> Result<()> {
    if let Some((epoch, operation)) =
        control::management::moves::queued_move_identity(tr, ns, serial).await?
    {
        let key = key(ns, serial);
        let mut turns = load::<Turns>(tr, &key).await?.unwrap_or_default();
        let now = tr.get_read_version().await?;
        turns.prune(tr, ns, serial, now);
        turns.move_turn = Some(MoveTurn {
            epoch,
            operation,
            expires: now.saturating_add(LEASE_VERSIONS),
        });
        turns.save(tr, &key)?;
    }
    Ok(())
}
