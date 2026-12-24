//! Reorder a bounded FIFO prefix of pending whole GETs by verified extents.
//! Requests still pass independent drive admission and physical proof.
use super::{DeviceCatalog, ExecRequest, LoadedRead};
use crate::daemon::media_read::range::{RangeOutput, StreamReadRequest};
use crate::managed_catalog::{DriveReadOwner, QUEUED_READ_WINDOW, VerifiedPhysicalPlan};
use std::collections::VecDeque;
use std::sync::mpsc;
use std::time::Duration;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(in crate::daemon) struct Demand<'a> {
    pool: Uuid,
    path: &'a str,
    object: (Uuid, u64),
    length: u64,
    output: &'a RangeOutput,
}

impl<'a> Demand<'a> {
    pub(in crate::daemon) fn new(
        target: &'a LoadedRead,
        request: StreamReadRequest,
        output: &'a RangeOutput,
    ) -> Option<Self> {
        let LoadedRead::File {
            path,
            pool,
            object: Some(object),
        } = target
        else {
            return None;
        };
        let StreamReadRequest::Whole {
            object: Some(expected),
            length,
        } = request
        else {
            return None;
        };
        (*object == expected && length != 0 && output.check_live().is_ok()).then_some(Self {
            pool: *pool,
            path,
            object: *object,
            length,
            output,
        })
    }
}

fn demand<'a>(request: &'a ExecRequest, owner: &DriveReadOwner) -> Option<Demand<'a>> {
    let ExecRequest::FdbStreamLoaded {
        target,
        owner: claim,
        request,
        output,
        ..
    } = request
    else {
        return None;
    };
    if *claim != (owner.claim.round, owner.volume) {
        return None;
    }
    Demand::new(target, *request, output)
}

pub(in crate::daemon) fn is_live_whole_read(request: &ExecRequest, owner: &DriveReadOwner) -> bool {
    demand(request, owner).is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    partition: char,
    start: u64,
    end: u64,
}

fn span(plan: &VerifiedPhysicalPlan) -> Option<Span> {
    let mut extents = plan.extents();
    let extent = extents.next()?.ok()?;
    let record = u64::from(plan.block_size());
    if extents.next().is_some()
        || record != crate::tape::commands::BATCH_RECORD_BYTES as u64
        || extent.partition != plan.partitions()[1]
        || extent.file_offset != 0
        || extent.byte_offset != 0
        || extent.byte_count != plan.length()
        || !plan.length().is_multiple_of(record)
    {
        return None;
    }
    Some(Span {
        partition: extent.partition,
        start: extent.start_block,
        end: extent.start_block.checked_add(plan.length() / record)?,
    })
}

/// Keep the first request and extend its contiguous, unambiguous physical
/// run. Any remaining requests retain FIFO order.
fn adjacent_order(spans: &[Span]) -> Vec<usize> {
    let Some(first) = spans.first() else {
        return Vec::new();
    };
    let mut remaining: Vec<_> = (1..spans.len()).collect();
    let mut order = vec![0];
    let mut next = first.end;
    loop {
        let mut matches = remaining.iter().enumerate().filter(|(_, index)| {
            spans[**index].partition == first.partition && spans[**index].start == next
        });
        let Some((position, &index)) = matches.next() else {
            break;
        };
        if matches.next().is_some() {
            break;
        }
        remaining.remove(position);
        order.push(index);
        next = spans[index].end;
    }
    order.extend(remaining);
    order
}

/// Preserve the FIFO head, then read forward through the remaining spans
/// before returning to the lowest block. Ambiguous windows keep the original
/// contiguous-only ordering.
fn physical_order(spans: &[Span]) -> Vec<usize> {
    let mut order: Vec<_> = (0..spans.len()).collect();
    if order.is_empty() {
        return order;
    }
    order.sort_unstable_by_key(|&index| spans[index].start);
    if order.windows(2).any(|pair| {
        let left = spans[pair[0]];
        let right = spans[pair[1]];
        left.partition != right.partition || left.end > right.start
    }) {
        return adjacent_order(spans);
    }
    let head = order
        .iter()
        .position(|&index| index == 0)
        .expect("FIFO head");
    order.rotate_left(head);
    order
}

fn collect_prefix(
    head: Demand<'_>,
    owner: &DriveReadOwner,
    requests: &mpsc::Receiver<ExecRequest>,
    pending: &mut VecDeque<ExecRequest>,
    deferred: &mut Option<ExecRequest>,
) -> bool {
    if head.output.check_live().is_err() {
        return false;
    }
    while deferred.is_none() && pending.len() + 1 < QUEUED_READ_WINDOW {
        let Ok(request) = requests.try_recv() else {
            break;
        };
        if demand(&request, owner).is_none_or(|next| next.pool != head.pool) {
            *deferred = Some(request);
            break;
        }
        pending.push_back(request);
    }
    true
}

/// Consume one existing FIFO prefix before the head issues body READs.
pub(in crate::daemon) async fn collect(
    control: &DeviceCatalog,
    head: Demand<'_>,
    owner: &DriveReadOwner,
    requests: &mpsc::Receiver<ExecRequest>,
    pending: &mut VecDeque<ExecRequest>,
    deferred: &mut Option<ExecRequest>,
) {
    if !collect_prefix(head, owner, requests, pending, deferred) || pending.len() < 2 {
        return;
    }
    let Some(members) = pending
        .iter()
        .map(|request| demand(request, owner))
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let paths: Vec<_> = std::iter::once(head)
        .chain(members)
        .map(|item| (item.path, item.object, item.length))
        .collect();
    let plans = tokio::time::timeout(
        Duration::from_millis(50),
        control.catalog.queued_read_plans(
            &control.serial,
            control.route,
            owner,
            head.pool,
            &paths,
            control.storage.index_bytes,
        ),
    )
    .await
    .ok()
    .flatten();
    let Some(spans) = plans
        .as_ref()
        .and_then(|plans| plans.iter().map(span).collect::<Option<Vec<_>>>())
    else {
        return;
    };
    // Cancellation during lookup stops reordering the entire prefix.
    if head.output.check_live().is_err()
        || pending
            .iter()
            .any(|request| demand(request, owner).is_none())
    {
        return;
    }
    let order = physical_order(&spans);
    if order.iter().copied().eq(0..spans.len()) {
        return;
    }
    log::debug!(
        target: "tape_rs::daemon::drive::ordered",
        "按物理位置调度整对象读取 spans={spans:?} order={order:?}"
    );
    let mut original: Vec<_> = pending.drain(..).map(Some).collect();
    pending.extend(
        order
            .into_iter()
            .skip(1)
            .map(|i| original[i - 1].take().expect("unique request order")),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed_catalog::DeviceClaim;
    use std::sync::Arc;

    fn extent(start: u64, end: u64) -> Span {
        Span {
            partition: 'b',
            start,
            end,
        }
    }

    #[test]
    fn adjacency_keeps_head_and_unmatched_fifo_suffix() {
        assert_eq!(
            adjacent_order(&[
                extent(10, 20),
                extent(30, 40),
                extent(99, 100),
                extent(20, 30),
                extent(50, 60)
            ]),
            [0, 3, 1, 2, 4]
        );
        assert_eq!(
            adjacent_order(&[extent(10, 20), extent(30, 40), extent(40, 50)]),
            [0, 1, 2]
        );
    }

    #[test]
    fn duplicate_or_other_partition_is_not_an_ordering_hint() {
        assert_eq!(
            adjacent_order(&[
                extent(10, 20),
                extent(30, 40),
                extent(20, 30),
                extent(20, 30)
            ]),
            [0, 1, 2, 3]
        );
        let other = Span {
            partition: 'a',
            start: 20,
            end: 30,
        };
        assert_eq!(
            adjacent_order(&[extent(10, 20), extent(30, 40), other]),
            [0, 1, 2]
        );
    }
    #[test]
    fn physical_order_keeps_fifo_head_and_wraps_at_most_once_across_gaps() {
        let spans = [
            extent(40, 50),
            extent(98, 108),
            extent(8, 18),
            extent(50, 58),
            extent(20, 30),
            extent(64, 88),
        ];
        assert_eq!(physical_order(&spans), [0, 3, 5, 1, 2, 4]);
        assert_eq!(
            physical_order(&[extent(10, 20), extent(44, 52), extent(30, 40)]),
            [0, 2, 1]
        );
    }

    #[test]
    fn physical_order_keeps_existing_ordering_when_a_window_is_ambiguous() {
        let duplicate = [
            extent(10, 20),
            extent(42, 50),
            extent(28, 36),
            extent(28, 36),
        ];
        let overlap = [extent(10, 20), extent(42, 50), extent(30, 43)];
        let other_partition = Span {
            partition: 'a',
            ..extent(24, 33)
        };
        for spans in [
            duplicate.as_slice(),
            overlap.as_slice(),
            &[extent(10, 20), extent(40, 50), other_partition],
        ] {
            assert_eq!(physical_order(spans), adjacent_order(spans));
        }
    }

    #[tokio::test]
    async fn prefix_never_crosses_control_or_cancellation() {
        use crate::daemon::media_read::range::{RangeFrame, pipe};
        let owner = DriveReadOwner {
            drive: "test".into(),
            claim: DeviceClaim { node: 1, round: 5 },
            volume: Uuid::new_v4(),
        };
        let pool = Uuid::new_v4();
        let permits = Arc::new(tokio::sync::Semaphore::new(32));
        let request = |name: &str| {
            let id = (Uuid::new_v4(), 1);
            let permit = Arc::new(permits.clone().try_acquire_owned().unwrap());
            let (output, receiver) = pipe(permit, Duration::from_secs(30));
            (
                ExecRequest::FdbStreamLoaded {
                    target: LoadedRead::File {
                        path: name.into(),
                        pool,
                        object: Some(id),
                    },
                    owner: (owner.claim.round, owner.volume),
                    request: StreamReadRequest::Whole {
                        object: Some(id),
                        length: 8 << 20,
                    },
                    prepared: None,
                    output,
                },
                receiver,
            )
        };
        let (head, _head_rx) = request("/head");
        let (next, _next_rx) = request("/next");
        let (later, _later_rx) = request("/later");
        let (tx, rx) = mpsc::channel();
        tx.send(next).unwrap();
        tx.send(ExecRequest::Shutdown { done: None }).unwrap();
        tx.send(later).unwrap();
        let mut pending = VecDeque::new();
        let mut deferred = None;
        assert!(collect_prefix(
            demand(&head, &owner).unwrap(),
            &owner,
            &rx,
            &mut pending,
            &mut deferred
        ));
        assert_eq!(pending.len(), 1);
        assert!(matches!(deferred, Some(ExecRequest::Shutdown { .. })));
        assert!(collect_prefix(
            demand(&head, &owner).unwrap(),
            &owner,
            &rx,
            &mut pending,
            &mut deferred
        ));
        assert_eq!(pending.len(), 1);
        assert_eq!(
            demand(&rx.try_recv().unwrap(), &owner).unwrap().path,
            "/later"
        );

        let (cancelled, cancelled_rx): (_, tokio::sync::mpsc::Receiver<RangeFrame>) =
            request("/cancelled");
        drop(cancelled_rx);
        let (later, _later_rx) = request("/later2");
        let (tx, rx) = mpsc::channel();
        tx.send(cancelled).unwrap();
        tx.send(later).unwrap();
        pending.clear();
        deferred = None;
        assert!(collect_prefix(
            demand(&head, &owner).unwrap(),
            &owner,
            &rx,
            &mut pending,
            &mut deferred
        ));
        assert!(pending.is_empty());
        assert!(matches!(
            deferred,
            Some(ExecRequest::FdbStreamLoaded { .. })
        ));
        assert_eq!(
            demand(&rx.try_recv().unwrap(), &owner).unwrap().path,
            "/later2"
        );

        // A larger burst leaves the ninth and following requests queued.
        let (tx, rx) = mpsc::channel();
        let mut receivers = Vec::new();
        for _ in 0..QUEUED_READ_WINDOW + 2 {
            let (next, receiver) = request("/bounded");
            tx.send(next).unwrap();
            receivers.push(receiver);
        }
        pending.clear();
        deferred = None;
        assert!(collect_prefix(
            demand(&head, &owner).unwrap(),
            &owner,
            &rx,
            &mut pending,
            &mut deferred
        ));
        assert_eq!(pending.len(), QUEUED_READ_WINDOW - 1);
        assert!(deferred.is_none());
        assert_eq!(rx.try_iter().count(), 3);
        drop(receivers);

        let (mut wrong, _receiver) = request("/wrong");
        if let ExecRequest::FdbStreamLoaded { owner: claim, .. } = &mut wrong {
            claim.0 += 1;
        }
        assert!(demand(&wrong, &owner).is_none());
        let (mut wrong, _receiver) = request("/wrong");
        if let ExecRequest::FdbStreamLoaded {
            request: StreamReadRequest::Whole { object, .. },
            ..
        } = &mut wrong
        {
            *object = Some((Uuid::new_v4(), 7));
        }
        assert!(demand(&wrong, &owner).is_none());
    }
}
