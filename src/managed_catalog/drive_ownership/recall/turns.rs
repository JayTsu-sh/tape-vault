//! Bounded next turns for competing cold reads. Only the original recall
//! record grants a physical step. These tickets have no device authority.
use super::*;

const MAX_TURNS: usize = 64;
const LEASE_VERSIONS: i64 = 15_000_000;
const RENEW_WITHIN: i64 = 5_000_000;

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
    fn prune(&mut self, now: i64) {
        self.reads.retain(|turn| turn.expires > now);
        if self
            .move_turn
            .as_ref()
            .is_some_and(|turn| turn.expires <= now)
        {
            self.move_turn = None;
        }
    }

    fn enqueue(&mut self, request: &RecallRequest, now: i64) {
        if request.write.is_some() {
            return;
        }
        if let Some(turn) = self.reads.iter_mut().find(|turn| turn.matches(request)) {
            if turn.expires <= now.saturating_add(RENEW_WITHIN) {
                turn.expires = now.saturating_add(LEASE_VERSIONS);
            }
        } else if self.reads.len() < MAX_TURNS {
            self.reads.push(Turn {
                pool: request.pool,
                volume: request.volume,
                expires: now.saturating_add(LEASE_VERSIONS),
            });
        }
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
    turns.prune(now);
    turns.enqueue(request, now);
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
    turns.prune(now);
    if let Some(turn) = &turns.move_turn {
        if control::management::moves::move_still_queued(tr, ns, serial, turn.epoch, turn.operation)
            .await?
        {
            turns.enqueue(request, now);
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
        turns.enqueue(request, now);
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
        turns.save_if_changed(&before, tr, &key)?;
    }
    Ok(())
}

pub(super) async fn yield_to_move(tr: &Transaction, ns: Uuid, serial: &str) -> Result<()> {
    if let Some((epoch, operation)) =
        control::management::moves::queued_move_identity(tr, ns, serial).await?
    {
        let key = key(ns, serial);
        let mut turns = load::<Turns>(tr, &key).await?.unwrap_or_default();
        let now = tr.get_read_version().await?;
        turns.prune(now);
        turns.move_turn = Some(MoveTurn {
            epoch,
            operation,
            expires: now.saturating_add(LEASE_VERSIONS),
        });
        turns.save(tr, &key)?;
    }
    Ok(())
}
