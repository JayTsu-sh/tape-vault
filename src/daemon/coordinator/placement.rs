//! 设备 owner 的软放置；实际接管仍经 Coordinator/Raft/PR。
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Library {
    pub candidates: BTreeSet<u64>,
    pub owner: Option<u64>,
}

/// Keep one computation in flight. Newer inputs replace the pending snapshot
/// without queuing more work or waiting for the older result on the Raft loop.
#[derive(Default)]
pub(crate) struct Plan {
    libraries: BTreeMap<String, Library>,
    pairs: Vec<(String, String)>,
    targets: BTreeMap<String, u64>,
    // Solved drive targets remain valid until that physical library changes.
    // Never promote an interim assignment to a solved plan.
    stable: BTreeMap<String, u64>,
    // First assignments observed while this solve is outstanding. An
    // assignment still protects the live device, but is not yet a reason
    // for the solver to prefer an unbalanced plan.
    interim: BTreeSet<String>,
    revision: u64,
    // Latest local change while the single worker is outstanding.
    changed_at: BTreeMap<String, u64>,
    pending: bool,
    worker: Option<std::sync::mpsc::Receiver<(u64, BTreeMap<String, u64>)>>,
}

fn compute(
    libraries: BTreeMap<String, Library>,
    pairs: Vec<(String, String)>,
) -> BTreeMap<String, u64> {
    if pairs.is_empty() {
        spread(&libraries)
    } else {
        with_reclaim_pairs(libraries, pairs)
    }
}

// Resolve overlapping requests in arrival order before prioritizing scarce
// paths. Already co-located healthy owners are also a fixed constraint.
fn feasible_pairs<'a>(
    rows: &BTreeMap<String, Library>,
    pairs: &'a [(String, String)],
) -> Vec<(&'a String, &'a String, BTreeSet<u64>)> {
    let mut assigned = BTreeSet::new();
    let mut feasible = Vec::new();
    for (source, dest) in pairs {
        if source == dest || assigned.contains(source) || assigned.contains(dest) {
            continue;
        }
        let (Some(a), Some(b)) = (rows.get(source), rows.get(dest)) else {
            continue;
        };
        let mut common = &a.candidates & &b.candidates;
        if common.is_empty() {
            continue;
        }
        if let Some(owner) = a
            .owner
            .filter(|n| b.owner == Some(*n) && common.contains(n))
        {
            common = [owner].into();
        }
        assigned.insert(source);
        assigned.insert(dest);
        feasible.push((source, dest, common));
    }
    if feasible.len() > 1 {
        // Order the provisional plan and large searches by the number of
        // equally good local choices, including pinned siblings and owners.
        let mut fixed = BTreeMap::<(&str, u64), usize>::new();
        let mut flexible = BTreeMap::<&str, usize>::new();
        let unpaired = rows
            .iter()
            .filter(|(scope, _)| !assigned.contains(*scope))
            .map(|(scope, row)| (scope, &row.candidates));
        let paired = feasible
            .iter()
            .flat_map(|(a, b, common)| [(*a, common), (*b, common)]);
        for (scope, candidates) in unpaired.chain(paired) {
            let Some((lib, _)) = drive_scope_parts(scope) else {
                continue;
            };
            match candidates.len() {
                0 => (),
                1 => {
                    *fixed
                        .entry((lib, *candidates.first().unwrap()))
                        .or_default() += 1
                }
                _ => *flexible.entry(lib).or_default() += 1,
            }
        }
        let local_cost = |a: &String, b: &String, node: u64| {
            let mut cost = (0, 0);
            for scope in [a, b] {
                if let Some((lib, _)) = drive_scope_parts(scope) {
                    cost.0 += fixed.get(&(lib, node)).copied().unwrap_or_default();
                }
                cost.1 += usize::from(rows[scope].owner != Some(node));
            }
            cost
        };
        // If every sibling is pinned, these first two cost components
        // are exact. No improvement in global load can outweigh them.
        for (a, b, common) in &mut feasible {
            if common.len() > 1
                && let Some((lib, _)) = drive_scope_parts(a)
                && drive_scope_parts(b).is_some_and(|(other, _)| other == lib)
                && flexible.get(lib) == Some(&2)
            {
                let best = common.iter().map(|n| local_cost(a, b, *n)).min().unwrap();
                common.retain(|n| local_cost(a, b, *n) == best);
            }
        }
        feasible.sort_by_cached_key(|(a, b, common)| {
            let best = common.iter().map(|n| local_cost(a, b, *n)).min().unwrap();
            let choices = common
                .iter()
                .filter(|n| local_cost(a, b, **n) == best)
                .count();
            (choices, common.len(), *a, *b)
        });
    }
    feasible
}

// Preserve live executors while the optimal plan is being computed. A missing
// owner gets a live candidate immediately, preferring a viable reclaim partner.
fn provisional(
    rows: &BTreeMap<String, Library>,
    pairs: &[(String, String)],
) -> BTreeMap<String, u64> {
    let mut result = BTreeMap::new();
    let mut global = BTreeMap::<u64, usize>::new();
    let mut counts = BTreeMap::<(&str, u64), usize>::new();
    for (scope, row) in rows {
        if let Some(node) = row
            .owner
            .filter(|n| row.candidates.contains(n))
            .or_else(|| (row.candidates.len() == 1).then(|| *row.candidates.first().unwrap()))
        {
            *counts
                .entry((drive_scope_parts(scope).map_or("", |v| v.0), node))
                .or_default() += 1;
            if drive_scope_parts(scope).is_some() {
                *global.entry(node).or_default() += 1;
            }
            result.insert(scope.clone(), node);
        }
    }
    // Estimate unavoidable sibling spread without scheduling those moves
    // on the Raft loop. Handle the most constrained paths first.
    let mut forecast = BTreeMap::<u64, usize>::new();
    let pairs = feasible_pairs(rows, pairs);
    if !pairs.is_empty() {
        let reserved: BTreeSet<_> = pairs.iter().flat_map(|(a, b, _)| [*a, *b]).collect();
        let mut projected = BTreeMap::<(&str, u64), usize>::new();
        let mut others: Vec<_> = rows
            .iter()
            .filter(|(s, _)| !reserved.contains(s))
            .filter_map(|(s, r)| drive_scope_parts(s).map(|(lib, _)| (lib, r)))
            .collect();
        others.sort_by_key(|(_, row)| row.candidates.len());
        for (lib, row) in others {
            if let Some(&node) = row.candidates.iter().min_by_key(|&&n| {
                (
                    projected.get(&(lib, n)).copied().unwrap_or(0),
                    row.owner != Some(n),
                    forecast.get(&n).copied().unwrap_or(0),
                )
            }) {
                *projected.entry((lib, node)).or_default() += 1;
                *forecast.entry(node).or_default() += 1;
            }
        }
    }
    // A busy worker or unrelated changes must not starve a reclaim pair.
    for (source, dest, candidates) in pairs {
        let (a, b) = (&rows[source], &rows[dest]);
        let left = drive_scope_parts(source).map_or("", |p| p.0);
        let right = drive_scope_parts(dest).map_or("", |p| p.0);
        let common = candidates.into_iter().min_by_key(|&id| {
            let held = usize::from(a.owner == Some(id)) + usize::from(b.owner == Some(id));
            let load = counts.get(&(left, id)).copied().unwrap_or_default()
                + if left == right {
                    0
                } else {
                    counts.get(&(right, id)).copied().unwrap_or_default()
                };
            (
                held != 2,
                load - held,
                2 - held,
                forecast.get(&id).copied().unwrap_or_default(),
                id,
            )
        });
        if let Some(node) = common {
            for (scope, library) in [(source, left), (dest, right)] {
                if !library.is_empty() {
                    *forecast.entry(node).or_default() += 1;
                }
                if let Some(old) = result.insert(scope.clone(), node) {
                    *counts.get_mut(&(library, old)).unwrap() -= 1;
                    if !library.is_empty() {
                        *global.get_mut(&old).unwrap() -= 1;
                    }
                }
                *counts.entry((library, node)).or_default() += 1;
                if !library.is_empty() {
                    *global.entry(node).or_default() += 1;
                }
            }
        }
    }
    // Leave scarce paths their feasible slots before flexible scopes.
    let mut unassigned: Vec<_> = rows
        .iter()
        .filter(|(scope, _)| !result.contains_key(*scope))
        .collect();
    unassigned.sort_by_key(|(_, row)| row.candidates.len());
    for (scope, row) in unassigned {
        let library = drive_scope_parts(scope).map_or("", |v| v.0);
        if let Some(node) = row.candidates.iter().copied().min_by_key(|n| {
            (
                counts.get(&(library, *n)).copied().unwrap_or_default(),
                if library.is_empty() {
                    0
                } else {
                    global.get(n).copied().unwrap_or_default()
                },
            )
        }) {
            result.insert(scope.clone(), node);
            *counts.entry((library, node)).or_default() += 1;
            if !library.is_empty() {
                *global.entry(node).or_default() += 1;
            }
        }
    }
    result
}

impl Plan {
    fn invalidate_changed_libraries(
        &mut self,
        rows: &BTreeMap<String, Library>,
        pairs: &[(String, String)],
    ) {
        if self.stable.is_empty() && self.worker.is_none() {
            return;
        }
        let mut changed = BTreeSet::new();
        // Path and owner changes normally leave the scope list intact.
        // Walk both sorted maps in lockstep on this Raft-loop hot path.
        if rows.keys().eq(self.libraries.keys()) {
            for ((scope, row), before) in rows.iter().zip(self.libraries.values()) {
                if row != before
                    && let Some((library, _)) = drive_scope_parts(scope)
                {
                    changed.insert(library);
                }
            }
        } else {
            for scope in rows.keys().chain(self.libraries.keys()) {
                if let Some((library, _)) = drive_scope_parts(scope)
                    && rows.get(scope) != self.libraries.get(scope)
                {
                    changed.insert(library);
                }
            }
        }
        // Pair order matters within one library, not across independent ones.
        fn local_pairs(pairs: &[(String, String)]) -> BTreeMap<&str, Vec<&(String, String)>> {
            let mut groups = BTreeMap::<_, Vec<_>>::new();
            for pair in pairs {
                for scope in [&pair.0, &pair.1] {
                    if let Some((library, _)) = drive_scope_parts(scope) {
                        groups.entry(library).or_default().push(pair);
                    }
                }
            }
            groups
        }
        if pairs != self.pairs {
            let before = local_pairs(&self.pairs);
            let after = local_pairs(pairs);
            for library in before.keys().chain(after.keys()) {
                if before.get(library) != after.get(library) {
                    changed.insert(*library);
                }
            }
        }
        if self.worker.is_some() {
            for library in &changed {
                self.changed_at.insert((*library).to_owned(), self.revision);
            }
        }
        if self.stable.is_empty() {
            return;
        }
        self.stable.retain(|scope, _| {
            drive_scope_parts(scope).is_some_and(|(lib, _)| !changed.contains(lib))
        });
        Self::retain_waiting_moves(&mut self.stable, rows);
    }

    fn retain_waiting_moves(stable: &mut BTreeMap<String, u64>, rows: &BTreeMap<String, Library>) {
        // Only an actual healthy migration needs a stable timer. A sibling
        // without candidates must not invalidate that move, and cold-only
        // libraries must consider any new global pins before first writeback.
        let waiting: BTreeSet<_> = rows
            .iter()
            .filter_map(|(scope, row)| {
                let (library, _) = drive_scope_parts(scope)?;
                let owner = row.owner?;
                (row.candidates.contains(&owner)
                    && stable.get(scope).is_some_and(|target| *target != owner))
                .then_some(library)
            })
            .collect();
        stable.retain(|scope, _| {
            drive_scope_parts(scope).is_some_and(|(library, _)| waiting.contains(library))
                && rows
                    .get(scope)
                    .is_some_and(|row| row.owner.is_some_and(|n| row.candidates.contains(&n)))
        });
    }

    // Constrain the solver itself. Overwriting its output could split a
    // reclaim pair or count a different node for a pending healthy move.
    fn inputs(&self) -> BTreeMap<String, Library> {
        let mut inputs = self.libraries.clone();
        for (scope, node) in &self.stable {
            if let Some(row) = inputs.get_mut(scope) {
                row.candidates = BTreeSet::from([*node]);
            }
        }
        inputs
    }

    fn solver_inputs(&self) -> BTreeMap<String, Library> {
        let mut inputs = self.inputs();
        for scope in &self.interim {
            if let Some(row) = inputs.get_mut(scope) {
                row.owner = None;
            }
        }
        inputs
    }

    fn install(&mut self, targets: BTreeMap<String, u64>) {
        // Raft may apply the first assignment after this result arrives.
        self.interim
            .retain(|scope| self.libraries[scope].owner.is_none());
        self.stable = targets
            .iter()
            .filter(|(scope, _)| drive_scope_parts(scope).is_some())
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        self.targets = targets;
        self.pending = false;
    }

    pub(crate) fn resolve(
        &mut self,
        libraries: BTreeMap<String, Library>,
        pairs: Vec<(String, String)>,
    ) -> &BTreeMap<String, u64> {
        if self.libraries != libraries || self.pairs != pairs {
            // Several revisions can be in flight before the first Raft
            // writeback. Track the scope, not just the last proposed node.
            self.interim.retain(|scope| {
                libraries.get(scope).is_some_and(|new| {
                    let old = &self.libraries[scope];
                    old.owner.is_none() || old.owner == new.owner
                })
            });
            self.revision += 1;
            self.invalidate_changed_libraries(&libraries, &pairs);
            self.pending = libraries.len() > 32
                || pairs.len() > 1
                || libraries
                    .values()
                    .map(|row| row.candidates.len())
                    .sum::<usize>()
                    > 192;
            self.libraries = libraries;
            self.pairs = pairs;
            if self.pending {
                self.targets = if self.stable.is_empty() {
                    provisional(&self.libraries, &self.pairs)
                } else {
                    provisional(&self.inputs(), &self.pairs)
                };
                for (scope, row) in &self.libraries {
                    if row.owner.is_none()
                        && drive_scope_parts(scope).is_some()
                        && self.targets.contains_key(scope)
                    {
                        self.interim.insert(scope.clone());
                    }
                }
            } else {
                self.install(compute(self.solver_inputs(), self.pairs.clone()));
            }
        }
        if let Some(worker) = &self.worker {
            match worker.try_recv() {
                Ok((version, targets)) => {
                    self.worker = None;
                    if version == self.revision {
                        self.install(targets);
                    } else if self.pending {
                        // Only local spread and healthy-owner costs survive a
                        // global revision. Recompute cold and paired targets
                        // against current constraints while the next solve runs.
                        self.stable
                            .extend(targets.into_iter().filter(|(scope, node)| {
                                drive_scope_parts(scope).is_some_and(|(lib, _)| {
                                    self.changed_at.get(lib).is_none_or(|v| *v <= version)
                                }) && self
                                    .libraries
                                    .get(scope)
                                    .is_some_and(|row| row.candidates.contains(node))
                            }));
                        Self::retain_waiting_moves(&mut self.stable, &self.libraries);
                        self.targets = provisional(&self.inputs(), &self.pairs);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return &self.targets,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.worker = None,
            }
        }
        if self.worker.is_none() {
            self.changed_at.clear();
        }
        if self.pending && self.worker.is_none() {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let revision = self.revision;
            let inputs = self.solver_inputs();
            let pairs = self.pairs.clone();
            if std::thread::Builder::new()
                .name("drive-placement".into())
                .spawn(move || {
                    let _ = tx.send((revision, compute(inputs, pairs)));
                })
                .is_ok()
            {
                self.worker = Some(rx);
            }
        }
        &self.targets
    }
}

/// Reclaim can use a common node only when both independent drive scopes
/// advertise a live candidate there. Preserve an already co-located pair.
pub(crate) fn with_reclaim_pairs(
    mut libraries: BTreeMap<String, Library>,
    pairs: impl IntoIterator<Item = (String, String)>,
) -> BTreeMap<String, u64> {
    let mut drive_pairs = Vec::new();
    let mut legacy_projection = None;
    let pairs: Vec<_> = pairs.into_iter().collect();
    for (source, destination, common) in feasible_pairs(&libraries, &pairs) {
        if drive_scope_parts(source).is_some() && drive_scope_parts(destination).is_some() {
            // Install every hard constraint before evaluating the first tie.
            // Even unpinned pairs can only use their shared candidate set.
            if common.len() > 1 {
                drive_pairs.push((source.clone(), destination.clone()));
            }
            libraries.get_mut(source).unwrap().candidates = common.clone();
            libraries.get_mut(destination).unwrap().candidates = common;
        } else {
            let (left, right) = (&libraries[source], &libraries[destination]);
            // Compatibility for legacy unqualified scope names.
            let projection = legacy_projection.get_or_insert_with(|| {
                let mut groups = BTreeMap::<_, BTreeMap<_, _>>::new();
                for (id, row) in &libraries {
                    let lib = drive_scope_parts(id).map_or("", |v| v.0).to_owned();
                    groups
                        .entry(lib)
                        .or_default()
                        .insert(id.clone(), row.clone());
                }
                groups.values().flat_map(spread).collect::<BTreeMap<_, _>>()
            });
            let node = common
                .into_iter()
                .min_by_key(|node| {
                    let moves = usize::from(left.owner != Some(*node))
                        + usize::from(right.owner != Some(*node));
                    let load = projection
                        .iter()
                        .filter(|(id, target)| {
                            *id != source && *id != destination && *target == node
                        })
                        .count();
                    (moves, load, *node)
                })
                .unwrap();
            for id in [source, destination] {
                libraries.get_mut(id).unwrap().candidates = [node].into();
                projection.insert(id.clone(), node);
            }
        }
    }
    spread_with_pairs(&libraries, &drive_pairs)
}

pub(crate) fn drive_scope_parts(scope: &str) -> Option<(&str, &str)> {
    scope.strip_prefix("@drive/")?.split_once('/')
}

/// 驱动器按物理库分散，再保留健康 owner，最后考虑驱动器全局负载。
/// 机械手和其他作用域独立沿用全局负载优先的策略。
pub(crate) fn spread(libraries: &BTreeMap<String, Library>) -> BTreeMap<String, u64> {
    spread_with_pairs(libraries, &[])
}

fn spread_with_pairs(
    libraries: &BTreeMap<String, Library>,
    pairs: &[(String, String)],
) -> BTreeMap<String, u64> {
    let (drives, others): (Vec<_>, Vec<_>) = libraries
        .iter()
        .filter(|(_, input)| !input.candidates.is_empty())
        .map(|(scope, input)| {
            let physical_library = drive_scope_parts(scope).map(|(library, _)| library);
            (scope, input, physical_library)
        })
        .partition(|(_, _, physical_library)| physical_library.is_some());
    let combinations = pairs.iter().fold(1usize, |n, (source, _)| {
        n.saturating_mul(libraries[source].candidates.len())
    });
    let mut plan = if combinations <= MAX_COMBINATIONS {
        match_scopes(&drives, true, pairs)
    } else {
        match_components(&drives, pairs)
    };
    plan.extend(match_scopes(&others, false, &[]));
    plan
}

const MAX_COMBINATIONS: usize = 64;

// Only shared candidate nodes couple load costs. Include unpaired drives
// in the traversal because they can link otherwise disjoint pairs.
fn match_components(
    drives: &[(&String, &Library, Option<&str>)],
    pairs: &[(String, String)],
) -> BTreeMap<String, u64> {
    let mut by_node = BTreeMap::<u64, Vec<usize>>::new();
    for (i, (_, row, _)) in drives.iter().enumerate() {
        for &node in &row.candidates {
            by_node.entry(node).or_default().push(i);
        }
    }
    let mut labels = vec![usize::MAX; drives.len()];
    let mut components = Vec::new();
    for i in 0..drives.len() {
        if labels[i] != usize::MAX {
            continue;
        }
        let label = components.len();
        components.push((Vec::new(), Vec::new()));
        let mut pending = vec![i];
        labels[i] = label;
        while let Some(index) = pending.pop() {
            for node in &drives[index].1.candidates {
                if let Some(neighbors) = by_node.remove(node) {
                    for next in neighbors {
                        if labels[next] == usize::MAX {
                            labels[next] = label;
                            pending.push(next);
                        }
                    }
                }
            }
        }
    }
    for (i, &row) in drives.iter().enumerate() {
        components[labels[i]].0.push(row);
    }
    for (source, dest) in pairs {
        let i = drives.binary_search_by_key(&source, |row| row.0).unwrap();
        components[labels[i]].1.push((source.clone(), dest.clone()));
    }
    components
        .into_iter()
        .flat_map(|(rows, pairs)| match_scopes(&rows, true, &pairs))
        .collect()
}

// 字典序成本直接表达各级优先级，无须根据配置规模计算权重。
type Cost = [i64; 3];

fn match_scopes(
    scopes: &[(&String, &Library, Option<&str>)],
    drives: bool,
    pairs: &[(String, String)],
) -> BTreeMap<String, u64> {
    let mut node_slots = BTreeMap::<u64, usize>::new();
    let mut library_slots = BTreeMap::<(&str, u64), usize>::new();
    for (_, input, physical_library) in scopes {
        for &node in &input.candidates {
            *node_slots.entry(node).or_default() += 1;
            if let Some(serial) = physical_library {
                *library_slots.entry((serial, node)).or_default() += 1;
            }
        }
    }
    let first_node = 1 + scopes.len();
    let first_library_node = first_node + node_slots.len();
    let sink = first_library_node + library_slots.len();
    let mut graph = vec![Vec::new(); sink + 1];
    let nodes: Vec<_> = node_slots.keys().copied().collect();
    let library_nodes: Vec<_> = library_slots.keys().copied().collect();
    for (i, (_, input, physical_library)) in scopes.iter().enumerate() {
        connect(&mut graph, 0, 1 + i, [0; 3]);
        for &node in &input.candidates {
            let target = if let Some(serial) = physical_library {
                first_library_node + library_nodes.binary_search(&(serial, node)).unwrap()
            } else {
                first_node + nodes.binary_search(&node).unwrap()
            };
            let moved = i64::from(input.owner != Some(node));
            let cost = if drives { [0, moved, 0] } else { [0, 0, moved] };
            connect(&mut graph, 1 + i, target, cost);
        }
    }
    for (i, ((_, node), slots)) in library_slots.into_iter().enumerate() {
        let target = first_node + nodes.binary_search(&node).unwrap();
        for slot in 0..slots {
            // 0, 2, 4, … 累加为 load*(load-1)，与负载平方只差固定的设备总数。
            connect(
                &mut graph,
                first_library_node + i,
                target,
                [2 * slot as i64, 0, 0],
            );
        }
    }
    for (i, slots) in node_slots.into_values().enumerate() {
        for slot in 0..slots {
            let load = 2 * slot as i64;
            let cost = if drives { [0, 0, load] } else { [0, load, 0] };
            connect(&mut graph, first_node + i, sink, cost);
        }
    }
    while augment(&mut graph, 0, sink).is_some() {}
    // Compare joint constraints, not split siblings. Bound the Cartesian
    // product; above the budget pin scarce pairs first. Keep only the best
    // and current trial alongside the original residual graph.

    let choices: Vec<_> = pairs
        .iter()
        .map(|(source, destination)| {
            let drives = [source, destination]
                .map(|id| scopes.binary_search_by_key(&id, |row| row.0).unwrap());
            scopes[drives[0]]
                .1
                .candidates
                .iter()
                .map(|node| {
                    drives.map(|i| {
                        let target = first_library_node
                            + library_nodes
                                .binary_search(&(scopes[i].2.unwrap(), *node))
                                .unwrap();
                        (1 + i, target)
                    })
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let combinations = choices
        .iter()
        .fold(1usize, |n, options| n.saturating_mul(options.len()));
    let mut remaining = choices.as_slice();
    while !remaining.is_empty() {
        let width = if combinations <= MAX_COMBINATIONS {
            remaining.len()
        } else if remaining.len() >= 2 && remaining[0].len().saturating_mul(remaining[1].len()) <= 6
        {
            // At most six trials per two pairs in a large connected component.
            2
        } else {
            1
        };
        let (group, rest) = remaining.split_at(width);
        remaining = rest;
        let mut best = None;
        for mut variant in 0..group.iter().map(Vec::len).product::<usize>() {
            let mut trial = graph.clone();
            let mut delta = [0; 3];
            // Mixed radix enumeration, most significant pair first in ties.
            for options in group.iter().rev() {
                for (drive, target) in options[variant % options.len()] {
                    let cost = pin_drive(&mut trial, drive, target);
                    for k in 0..3 {
                        delta[k] += cost[k];
                    }
                }
                variant /= options.len();
            }
            if best.as_ref().is_none_or(|(cost, _)| delta < *cost) {
                best = Some((delta, trial));
            }
        }
        graph = best.unwrap().1;
    }
    scopes
        .iter()
        .enumerate()
        .filter_map(|(i, (scope, _, _))| {
            let edge = graph[1 + i]
                .iter()
                .find(|e| (first_node..sink).contains(&e.to) && graph[e.to][e.reverse].available)?;
            let node = if drives {
                library_nodes[edge.to - first_library_node].1
            } else {
                nodes[edge.to - first_node]
            };
            Some(((*scope).clone(), node))
        })
        .collect()
}

#[derive(Clone)]
struct Edge {
    to: usize,
    reverse: usize,
    cost: Cost,
    available: bool,
}

fn connect(graph: &mut [Vec<Edge>], from: usize, to: usize, cost: Cost) {
    let reverse = graph[to].len();
    let forward = graph[from].len();
    graph[from].push(Edge {
        to,
        reverse,
        cost,
        available: true,
    });
    graph[to].push(Edge {
        to: from,
        reverse: forward,
        cost: cost.map(|part| -part),
        available: false,
    });
}

// Freeze one drive by removing every outgoing choice. Its old assignment
// leaves a one-unit deficit. The cheapest path from the new library slot
// to the old one restores flow conservation at minimum additional cost.
fn pin_drive(graph: &mut [Vec<Edge>], drive: usize, target: usize) -> Cost {
    let old = graph[drive]
        .iter()
        .find(|e| e.to != 0 && !e.available)
        .unwrap()
        .clone();
    let new = graph[drive]
        .iter()
        .find(|e| e.to == target)
        .unwrap()
        .clone();
    for edge in &mut graph[drive] {
        if edge.to != 0 {
            edge.available = false;
        }
    }
    if old.to == target {
        return [0; 3];
    }
    graph[old.to][old.reverse].available = false;
    graph[new.to][new.reverse].available = true;
    let delta = augment(graph, target, old.to).expect("both candidate slots have capacity");
    std::array::from_fn(|k| delta[k] + new.cost[k] - old.cost[k])
}

// 最短增广路允许重新安排受限库，避免逐库贪心把唯一可用节点占满。
fn augment(graph: &mut [Vec<Edge>], start: usize, sink: usize) -> Option<Cost> {
    let mut distance = vec![[i64::MAX; 3]; graph.len()];
    let mut previous = vec![None; graph.len()];
    let mut queued = vec![false; graph.len()];
    let mut queue = VecDeque::from([start]);
    distance[start] = [0; 3];
    queued[start] = true;
    while let Some(from) = queue.pop_front() {
        queued[from] = false;
        for (index, edge) in graph[from].iter().enumerate() {
            if !edge.available {
                continue;
            }
            let cost = std::array::from_fn(|i| distance[from][i] + edge.cost[i]);
            if cost < distance[edge.to] {
                distance[edge.to] = cost;
                previous[edge.to] = Some((from, index));
                if !queued[edge.to] {
                    queue.push_back(edge.to);
                    queued[edge.to] = true;
                }
            }
        }
    }
    let mut at = sink;
    previous[at]?;
    while at != start {
        let (from, index) = previous[at].unwrap();
        let edge = &mut graph[from][index];
        edge.available = false;
        let reverse = edge.reverse;
        graph[at][reverse].available = true;
        at = from;
    }
    Some(distance[sink])
}

#[cfg(test)]
mod tests {
    #[test]
    fn separate_node_sets_keep_joint_pair_choices() {
        check_large_pair_plan(true, "D E F G H");
        // Interleave an independent pair between A and B in scope order.
        check_large_pair_plan(true, "AA D E F G");
    }
    #[test]
    fn single_healthy_owners_keep_joint_pair_choices() {
        check_large_pair_plan(false, "D E F");
    }
    fn check_large_pair_plan(disjoint: bool, extra: &str) {
        let (a, b, c, d) = ("@drive/A/0", "@drive/A/1", "@drive/B/0", "@drive/B/1");
        let mut rows = libraries(&[
            (a, &[1, 2], Some(1)),
            (b, &[1, 2], Some(2)),
            (c, &[1, 3], Some(1)),
            (d, &[1, 3], Some(3)),
            ("@drive/C/0", &[2], Some(2)),
            ("@drive/C/1", &[3], Some(3)),
            ("@drive/C/2", &[3], Some(3)),
            ("@drive/C/3", &[3], Some(3)),
        ]);
        let mut pairs = vec![(a.to_owned(), b.to_owned()), (c.to_owned(), d.to_owned())];
        for lib in extra.split_whitespace() {
            let x = format!("@drive/{lib}/0");
            let y = format!("@drive/{lib}/1");
            let (nodes, owners) = if disjoint {
                (vec![4, 5], [Some(4), Some(5)])
            } else {
                (vec![1, 2, 3], [Some(1), None])
            };
            rows.extend(libraries(&[
                (&x, &nodes, owners[0]),
                (&y, &nodes, owners[1]),
            ]));
            pairs.push((x, y));
        }
        if !disjoint {
            for i in 0..12 {
                let n = 2 + i % 2;
                rows.insert(
                    format!("@drive/C/pin{i}"),
                    Library {
                        owner: Some(n),
                        candidates: [n].into(),
                    },
                );
            }
        }
        let targets = with_reclaim_pairs(rows, pairs.clone());
        for (x, y) in pairs {
            assert_eq!(targets[&x], targets[&y]);
        }
        let loads = [1, 2, 3].map(|n| targets.values().filter(|v| **v == n).count());
        assert_eq!(loads, if disjoint { [2, 3, 3] } else { [8, 9, 9] });
    }
    #[test]
    fn equally_flexible_pairs_compare_joint_load_without_splitting_the_second_pair() {
        let (a, b, c, d) = ("@drive/A/0", "@drive/A/1", "@drive/B/0", "@drive/B/1");
        let rows = libraries(&[
            (a, &[1, 2], Some(1)),
            (b, &[1, 2], Some(2)),
            (c, &[1, 3], Some(1)),
            (d, &[1, 3], Some(3)),
            ("@drive/C/0", &[2], Some(2)),
            ("@drive/C/1", &[3], Some(3)),
            ("@drive/C/2", &[3], Some(3)),
            ("@drive/C/3", &[3], Some(3)),
        ]);
        // Both choices for A tie if B can split. Joint loads are 2/3/3,
        // compared with 4/1/3 when A takes node 1 first.
        let targets = with_reclaim_pairs(rows, [(a.into(), b.into()), (c.into(), d.into())]);
        assert_eq!([a, b, c, d].map(|id| targets[id]), [2, 2, 1, 1]);
    }

    #[test]
    fn flexible_pair_accounts_for_other_library_spread_in_either_order() {
        let (a, b, c, d) = ("@drive/A/0", "@drive/A/1", "@drive/B/0", "@drive/B/1");
        let rows = libraries(&[
            (a, &[1, 2], Some(1)),
            (b, &[1, 2], Some(2)),
            (c, &[1, 2], Some(1)),
            (d, &[1, 2], Some(2)),
            ("@drive/B/2", &[2], Some(2)),
            ("@drive/C/0", &[1], Some(1)),
        ]);
        let mut pairs = [(a.to_owned(), b.to_owned()), (c.to_owned(), d.to_owned())];
        for _ in 0..2 {
            let staged = provisional(&rows, &pairs);
            assert_eq!([a, b, c, d].map(|id| staged[id]), [2, 2, 1, 1]);
            let targets = with_reclaim_pairs(rows.clone(), pairs.clone());
            assert_eq!(
                [a, b, c, d].map(|id| targets[id]),
                [2, 2, 1, 1],
                "{pairs:?}"
            );
            pairs.reverse();
        }
    }
    #[test]
    fn flexible_pair_accounts_for_other_pairs_healthy_owner_in_either_order() {
        let (a, b, c, d) = ("@drive/A/0", "@drive/A/1", "@drive/B/0", "@drive/B/1");
        for owner in [None, Some(3)] {
            let rows = libraries(&[
                (a, &[1, 2], Some(1)),
                (b, &[1, 2], Some(2)),
                (c, &[1, 2], Some(1)),
                (d, &[1, 2], owner),
            ]);
            let mut pairs = [(a.to_owned(), b.to_owned()), (c.to_owned(), d.to_owned())];
            for _ in 0..2 {
                let staged = provisional(&rows, &pairs);
                assert_eq!([a, b, c, d].map(|id| staged[id]), [2, 2, 1, 1]);
                let targets = with_reclaim_pairs(rows.clone(), pairs.clone());
                assert_eq!(
                    [a, b, c, d].map(|id| targets[id]),
                    [2, 2, 1, 1],
                    "{pairs:?} {owner:?}"
                );
                pairs.reverse();
            }
        }
    }
    #[test]
    fn flexible_pair_accounts_for_another_pairs_only_common_node_in_either_order() {
        let (a, b, c, d) = ("@drive/A/0", "@drive/A/1", "@drive/B/0", "@drive/B/1");
        let rows = libraries(&[
            (a, &[1, 2], Some(1)),
            (b, &[1, 2], Some(2)),
            (c, &[1], Some(1)),
            (d, &[1, 2], Some(2)),
        ]);
        let mut pairs = [(a.to_owned(), b.to_owned()), (c.to_owned(), d.to_owned())];
        for _ in 0..2 {
            let staged = provisional(&rows, &pairs);
            assert_eq!([a, b, c, d].map(|id| staged[id]), [2, 2, 1, 1]);
            let targets = with_reclaim_pairs(rows.clone(), pairs.clone());
            assert_eq!(
                [a, b, c, d].map(|id| targets[id]),
                [2, 2, 1, 1],
                "{pairs:?}"
            );
            pairs.reverse();
        }
    }

    #[test]
    fn balanced_library_should_not_change_flexible_sibling_tie_break() {
        let a = "@drive/A/0";
        let b = "@drive/A/1";
        let mut rows = libraries(&[
            (a, &[1, 2], Some(1)),
            (b, &[1, 2], Some(2)),
            ("@drive/C/0", &[1], None),
            ("@drive/B/0", &[2, 3], None),
        ]);
        for i in 0..63 {
            let node = 1 + i % 3;
            rows.insert(
                format!("@drive/D/{i}"),
                Library {
                    owner: Some(node),
                    candidates: [node].into(),
                },
            );
        }
        let pairs = [(a.to_owned(), b.to_owned())];
        let targets = with_reclaim_pairs(rows.clone(), pairs.clone());
        assert_eq!((targets[a], targets[b], targets["@drive/B/0"]), (2, 2, 3));
        for id in ["A", "B", "C", "D"] {
            rows.insert(
                id.to_owned(),
                Library {
                    owner: Some(1),
                    candidates: [1].into(),
                },
            );
        }
        let targets = with_reclaim_pairs(rows, pairs);
        assert_eq!((targets[a], targets[b], targets["@drive/B/0"]), (2, 2, 3));
    }

    #[test]
    fn later_pair_cannot_reroute_an_already_pinned_pair() {
        let (a, b, c, d) = ("@drive/A/a", "@drive/A/b", "@drive/A/c", "@drive/A/d");
        let input = libraries(&[
            (a, &[1, 2], Some(1)),
            (b, &[1, 2], Some(2)),
            (c, &[1, 2], Some(1)),
            (d, &[1, 2], Some(2)),
        ]);
        let targets = with_reclaim_pairs(input, [(a.into(), b.into()), (c.into(), d.into())]);
        assert_eq!([a, b, c, d].map(|id| targets[id]), [1, 1, 2, 2]);
    }

    #[test]
    fn stale_worker_spreads_only_unchanged_libraries_after_path_recovery() {
        let (a, b, c, d) = ("@drive/A/a", "@drive/A/b", "@drive/B/c", "@drive/B/d");
        let mut rows = libraries(&[
            (a, &[1], Some(1)),
            (b, &[1], Some(1)),
            (c, &[1], Some(1)),
            (d, &[1], Some(1)),
        ]);
        for i in 0..29 {
            rows.insert(
                format!("@drive/C/{i}"),
                Library {
                    owner: Some(1),
                    candidates: [1].into(),
                },
            );
        }
        let mut plan = Plan {
            libraries: rows.clone(),
            ..Default::default()
        };
        plan.install(spread(&rows));
        for scope in [a, b, c, d] {
            rows.get_mut(scope).unwrap().candidates.insert(2);
        }
        let (tx, rx) = std::sync::mpsc::channel();
        plan.worker = Some(rx);
        plan.resolve(rows.clone(), vec![]);
        let answer = (plan.revision, compute(plan.solver_inputs(), vec![]));
        assert_ne!(answer.1[c], answer.1[d]);
        let pairs = vec![(c.to_owned(), d.to_owned())];
        plan.resolve(rows.clone(), pairs.clone());
        tx.send(answer).unwrap();
        let targets = plan.resolve(rows, pairs);
        assert_eq!(targets[c], targets[d]);
        assert_ne!(targets[a], targets[b]);
        assert!(plan.pending);
    }
    #[test]
    fn waiting_migration_does_not_pin_independent_cold_sibling() {
        let a = "@drive/A/a";
        let b = "@drive/A/b";
        let c = "@drive/A/c";
        let mut rows = libraries(&[
            (a, &[1, 2], Some(1)),
            (b, &[1, 2], Some(1)),
            (c, &[3, 4], None),
        ]);
        let mut plan = Plan::default();
        let prev = plan.resolve(rows.clone(), vec![]).clone();
        assert_ne!(prev[a], prev[b]);
        assert_eq!(prev[c], 3);
        for i in 0..32 {
            rows.insert(
                format!("@drive/B/{i}"),
                Library {
                    owner: None,
                    candidates: [3].into(),
                },
            );
        }
        let (_tx, rx) = std::sync::mpsc::channel();
        plan.worker = Some(rx);
        let next = plan.resolve(rows, vec![]);
        assert_eq!((next[a], next[b], next[c]), (prev[a], prev[b], 4));
        plan.install(compute(plan.inputs(), vec![]));
        assert_eq!(
            (plan.targets[a], plan.targets[b], plan.targets[c]),
            (prev[a], prev[b], 4)
        );
    }
    #[test]
    fn cold_targets_follow_new_pins_before_owner_writeback() {
        let a = "@drive/A/a";
        let b = "@drive/A/b";
        let mut rows = libraries(&[(a, &[1, 2], None)]);
        let mut plan = Plan::default();
        assert_eq!(plan.resolve(rows.clone(), vec![])[a], 1);
        for i in 0..32 {
            rows.insert(
                format!("@drive/B/{i}"),
                Library {
                    owner: None,
                    candidates: [1].into(),
                },
            );
        }
        let (_tx, rx) = std::sync::mpsc::channel();
        plan.worker = Some(rx);
        assert_eq!(plan.resolve(rows.clone(), vec![])[a], 2);
        plan.install(compute(rows.clone(), vec![]));
        assert_eq!(plan.targets[a], 2);
        rows.insert(b.to_owned(), rows[a].clone());
        let pairs = vec![(a.to_owned(), b.to_owned())];
        assert_eq!(plan.resolve(rows.clone(), pairs.clone())[a], 2);
        plan.install(compute(rows, pairs));
        assert_eq!((plan.targets[a], plan.targets[b]), (2, 2));
    }
    #[test]
    fn first_assignment_accounts_for_pinned_global_load() {
        let a = "@drive/A/a";
        let mut rows = libraries(&[(a, &[1, 2], None)]);
        for i in 0..32 {
            rows.insert(
                format!("@drive/B/{i}"),
                Library {
                    owner: Some(1),
                    candidates: [1].into(),
                },
            );
        }
        let mut plan = Plan::default();
        let (_tx, rx) = std::sync::mpsc::channel();
        plan.worker = Some(rx);
        let target = plan.resolve(rows.clone(), vec![])[a];
        rows.get_mut(a).unwrap().owner = Some(target);
        assert_eq!(target, 2);
        assert_eq!(spread(&rows)[a], 2);
    }
    #[test]
    fn healthy_spread_survives_other_library_changes() {
        let mut plan = Plan::default();
        let a = "@drive/A/a";
        let b = "@drive/A/b";
        let mut rows = libraries(&[
            (a, &[1, 2, 3], Some(1)),
            (b, &[1, 2, 3], Some(1)),
            ("@drive/A/offline", &[], None),
        ]);
        for i in 0..32 {
            rows.insert(
                format!("@drive/B/{i}"),
                Library {
                    owner: Some(1),
                    candidates: [1, 2, 3].into(),
                },
            );
        }
        for i in 0..4 {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                plan.resolve(rows.clone(), vec![]);
                if !plan.pending {
                    break;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let expected = (plan.targets[a], plan.targets[b]);
            assert_ne!(expected.0, expected.1);
            rows.get_mut("@drive/B/0").unwrap().candidates = if i % 2 == 0 {
                [1, 2].into()
            } else {
                [1, 2, 3].into()
            };
            let next = plan.resolve(rows.clone(), vec![]);
            assert_eq!((next[a], next[b]), expected);
        }
    }
    #[test]
    fn pair_tie_accounts_for_a_flexible_sibling() {
        let a = "@drive/A/0";
        let b = "@drive/A/1";
        let rows = libraries(&[
            (a, &[1, 2], Some(1)),
            (b, &[1, 2], Some(2)),
            ("@drive/C/0", &[1], None),
            ("@drive/B/0", &[2, 3], None),
        ]);
        let pairs = vec![(a.to_owned(), b.to_owned())];
        let mut plan = Plan::default();
        let targets = plan.resolve(rows, pairs);
        assert_eq!((targets[a], targets[b], targets["@drive/B/0"]), (2, 2, 3));
    }
    #[test]
    fn cold_start_balances_constrained_libraries_after_writeback() {
        for (overlapping, late, change) in [
            (false, false, false),
            (false, true, false),
            (true, false, false),
            (true, true, false),
            (true, false, true),
            (true, true, true),
        ] {
            let mut rows = BTreeMap::new();
            for i in 0..18 {
                let row = Library {
                    owner: None,
                    candidates: if overlapping {
                        match i {
                            0 => [1, 2].into(),
                            1 | 2 => [1, 3].into(),
                            _ => [i % 3 + 1].into(),
                        }
                    } else if i < 6 {
                        [1, 2, 3].into()
                    } else {
                        [1, 2].into()
                    },
                };
                rows.insert(format!("L{i:02}"), row.clone());
                rows.insert(format!("@drive/L{i:02}/0"), row);
            }
            let load = |targets: &BTreeMap<String, u64>| {
                let mut counts = [0; 3];
                for (scope, node) in targets {
                    if scope.starts_with("@drive/") {
                        counts[*node as usize - 1] += 1;
                    }
                }
                counts
            };
            let mut plan = Plan::default();
            let (tx, rx) = std::sync::mpsc::channel();
            plan.worker = Some(rx);
            let first = plan.resolve(rows.clone(), vec![]).clone();
            assert!(plan.pending);
            if change {
                rows.get_mut("@drive/L00/0").unwrap().candidates.insert(3);
                plan.resolve(rows.clone(), vec![]);
            }
            let mut tx = Some(tx);
            if late {
                drop(tx.take());
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
                while plan.pending {
                    plan.resolve(rows.clone(), vec![]);
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::yield_now();
                }
                assert_eq!(load(&plan.targets), [6; 3]);
            }
            for (scope, row) in &mut rows {
                row.owner = Some(first[scope]);
            }
            plan.resolve(rows.clone(), vec![]);
            drop(tx);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while plan.pending {
                plan.resolve(rows.clone(), vec![]);
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            if !overlapping {
                assert_eq!(load(&first), [6; 3]);
            }
            assert_eq!(load(&plan.targets), [6; 3], "first={:?}", load(&first));
        }
    }

    #[test]
    fn paired_placement_counts_constrained_spread() {
        for prior in [None, Some(3)] {
            let a = "@drive/A/0";
            let b = "@drive/A/1";
            let mut input = libraries(&[
                (a, &[1, 2], Some(1)),
                (b, &[1, 2], Some(2)),
                ("@drive/B/0", &[1, 3], prior),
                ("@drive/B/1", &[1, 3], prior),
            ]);
            let mut plan = Plan::default();
            let staged = provisional(&input, &[(a.into(), b.into())]);
            assert_eq!((staged[a], staged[b]), (2, 2));
            for _ in 0..2 {
                let targets = plan.resolve(input.clone(), vec![(a.into(), b.into())]);
                assert_eq!((targets[a], targets[b]), (2, 2));
                for (k, v) in &mut input {
                    v.owner = Some(targets[k]);
                }
            }
        }
    }

    #[test]
    fn reclaim_survives_unrelated_churn_and_counts_pinned_drives() {
        let mut input: BTreeMap<_, _> = (0..40)
            .map(|i| {
                (
                    format!("@drive/B/{i}"),
                    Library {
                        candidates: [1, 2].into(),
                        owner: Some(1),
                    },
                )
            })
            .collect();
        let mut plan = Plan::default();
        let (_tx, rx) = std::sync::mpsc::channel();
        plan.worker = Some(rx);
        for i in 0..4 {
            input.insert(
                format!("@drive/A/{i}"),
                Library {
                    candidates: if i < 2 { [1, 2].into() } else { [1].into() },
                    owner: (i >= 2).then_some(1),
                },
            );
        }
        let a = "@drive/A/0";
        let b = "@drive/A/1";
        for i in 0..4 {
            input.get_mut("@drive/B/0").unwrap().owner = Some(i % 2 + 1);
            let targets = plan.resolve(input.clone(), vec![(a.into(), b.into())]);
            assert_eq!((targets[a], targets[b]), (2, 2));
            input.get_mut("@drive/A/2").unwrap().owner = None;
            input.get_mut("@drive/A/3").unwrap().owner = None;
            if i == 0 {
                continue;
            }
            input.get_mut(a).unwrap().owner = Some(1);
            input.get_mut(b).unwrap().owner = Some(2);
        }
    }
    use super::*;

    #[test]
    fn large_plan_discards_stale_work_and_fences_failed_owner_without_waiting() {
        let mut plan = Plan::default();
        let mut input: BTreeMap<_, _> = (0..40)
            .map(|i| {
                (
                    format!("@drive/A/{i}"),
                    Library {
                        candidates: [1, 2].into(),
                        owner: Some(1),
                    },
                )
            })
            .collect();
        let (tx, rx) = std::sync::mpsc::channel();
        plan.worker = Some(rx);
        let source = "@drive/A/0";
        let dest = "@drive/A/1";
        let pairs = vec![(source.into(), dest.into())];
        plan.resolve(input.clone(), pairs.clone());
        let old = plan.revision;
        input.get_mut(source).unwrap().candidates.remove(&1);
        input.get_mut(dest).unwrap().owner = Some(2);
        let temporary = plan.resolve(input.clone(), pairs.clone());
        assert_eq!(temporary[source], 2);
        assert_eq!(temporary[dest], 2);
        tx.send((old, BTreeMap::from([(source.into(), 1)])))
            .unwrap();
        assert_eq!(plan.resolve(input.clone(), pairs.clone())[source], 2);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while plan.pending {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
            plan.resolve(input.clone(), pairs.clone());
        }
        assert_eq!(plan.targets, compute(input, pairs));
    }

    #[test]
    fn placement_64_libraries_single_change_raft_latency() {
        let mut plan = Plan::default();
        let mut rows = BTreeMap::new();
        for l in 0..64 {
            for d in 0..64 {
                rows.insert(
                    format!("@drive/{l}/{d}"),
                    Library {
                        owner: Some((l * 64 + d) % 6 + 1),
                        candidates: (1..=6).collect(),
                    },
                );
            }
        }
        for change in 0..3 {
            if change == 1 {
                rows.get_mut("@drive/0/0").unwrap().owner = Some(2);
            }
            if change == 2 {
                rows.get_mut("@drive/0/0").unwrap().candidates.remove(&2);
            }
            let input = rows.clone();
            let start = std::time::Instant::now();
            let targets = plan.resolve(input, vec![]);
            let elapsed = start.elapsed();
            eprintln!("placement change {change} took {elapsed:?}");
            assert_eq!(targets.len(), 4096);
            assert!(elapsed < std::time::Duration::from_secs(1));
            if change == 2 {
                assert_ne!(targets["@drive/0/0"], 2);
            }
        }
    }
    fn libraries(rows: &[(&str, &[u64], Option<u64>)]) -> BTreeMap<String, Library> {
        rows.iter()
            .map(|(id, nodes, owner)| {
                (
                    (*id).into(),
                    Library {
                        candidates: nodes.iter().copied().collect(),
                        owner: *owner,
                    },
                )
            })
            .collect()
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn reclaim_pair_uses_a_common_candidate_and_keeps_an_existing_pair() {
        let pair = [("source".into(), "destination".into())];
        let plan = with_reclaim_pairs(
            libraries(&[
                ("source", &[1, 2], Some(1)),
                ("destination", &[2, 3], Some(3)),
                ("unrelated", &[2, 3], Some(2)),
            ]),
            pair.clone(),
        );
        assert_eq!(plan["source"], 2);
        assert_eq!(plan["destination"], 2);
        assert_eq!(plan["unrelated"], 3);
        let plan = with_reclaim_pairs(
            libraries(&[
                ("source", &[1, 2], Some(2)),
                ("destination", &[1, 2], Some(2)),
            ]),
            pair.clone(),
        );
        assert_eq!(plan["source"], 2);
        assert_eq!(plan["destination"], 2);
        let plan = with_reclaim_pairs(
            libraries(&[("source", &[1], Some(1)), ("destination", &[3], Some(3))]),
            pair,
        );
        assert_eq!(plan["source"], 1);
        assert_eq!(plan["destination"], 3);
    }

    #[test]
    fn reclaim_pair_ignores_changer_load() {
        let input = libraries(&[
            ("A", &[2], Some(2)),
            ("B", &[2], Some(2)),
            ("@drive/A/a", &[1, 2], Some(1)),
            ("@drive/A/b", &[1, 2], Some(2)),
            ("@drive/B/a", &[1], Some(1)),
        ]);
        let mut plan = Plan::default();
        let targets = plan.resolve(input, vec![("@drive/A/a".into(), "@drive/A/b".into())]);
        assert_eq!(targets["@drive/A/a"], 2);
    }
    #[test]
    fn reclaim_pair_avoids_unrelated_migration() {
        let input = libraries(&[
            ("A", &[2], Some(2)),
            ("@drive/A/a", &[1, 2, 3], Some(1)),
            ("@drive/A/b", &[1, 2, 3], Some(2)),
            ("@drive/A/c", &[1, 2, 3], Some(1)),
            ("@drive/A/d", &[1, 2, 3], Some(3)),
        ]);
        let mut plan = Plan::default();
        let targets = plan.resolve(input, vec![("@drive/A/a".into(), "@drive/A/b".into())]);
        assert_eq!(
            ["a", "b", "c", "d"].map(|id| targets[&format!("@drive/A/{id}")]),
            [2, 2, 1, 3]
        );
    }

    #[test]
    fn drives_spread_within_each_library_even_when_cluster_load_is_balanced() {
        let mut input = libraries(&[
            ("@drive/A/first", &[1, 2], Some(1)),
            ("@drive/A/second", &[1, 2], Some(1)),
            ("@drive/B/first", &[1, 2], Some(2)),
            ("@drive/B/second", &[1, 2], Some(2)),
        ]);
        let plan = spread(&input);
        assert_ne!(plan["@drive/A/first"], plan["@drive/A/second"]);
        assert_ne!(plan["@drive/B/first"], plan["@drive/B/second"]);
        assert_eq!(
            plan.iter()
                .filter(|(id, node)| input[*id].owner == Some(**node))
                .count(),
            2
        );
        for (id, library) in &mut input {
            library.owner = Some(plan[id]);
        }
        assert_eq!(spread(&input), plan);
    }

    #[test]
    fn two_and_four_drives_spread_when_all_three_nodes_regain_paths() {
        let drives = [
            "@drive/A/first",
            "@drive/A/second",
            "@drive/A/third",
            "@drive/A/fourth",
        ];
        for (count, expected) in [(2, [0, 1, 1]), (4, [1, 1, 2])] {
            let rows: Vec<_> = drives[..count]
                .iter()
                .map(|scope| (*scope, &[1][..], Some(1)))
                .collect();
            let mut input = libraries(&rows);
            assert_eq!(
                spread(&input).values().copied().collect::<Vec<_>>(),
                vec![1; count]
            );

            for drive in input.values_mut() {
                drive.candidates.extend([2, 3]);
            }
            let plan = spread(&input);
            let mut loads =
                [1, 2, 3].map(|node| plan.values().filter(|owner| **owner == node).count());
            loads.sort();
            assert_eq!(loads, expected);
            assert_eq!(
                plan.values().filter(|owner| **owner == 1).count(),
                expected[2]
            );
            for (id, drive) in &mut input {
                drive.owner = Some(plan[id]);
            }
            assert_eq!(spread(&input), plan);
        }
    }

    #[test]
    fn asymmetric_drive_paths_preserve_equally_spread_healthy_owners() {
        let mut input = libraries(&[
            ("@drive/A/first", &[1], Some(1)),
            ("@drive/A/second", &[1], Some(1)),
            ("@drive/A/third", &[1, 2], Some(2)),
            ("@drive/A/fourth", &[1, 2, 3], Some(1)),
            ("@drive/B/first", &[1, 2, 3], Some(1)),
            ("@drive/B/second", &[1, 2, 3], Some(2)),
            ("A", &[1, 2, 3], Some(3)),
        ]);
        let plan = spread(&input);
        assert_eq!(plan["@drive/A/first"], 1);
        assert_eq!(plan["@drive/A/second"], 1);
        assert_eq!(plan["@drive/A/third"], 2);
        assert_eq!(plan["@drive/A/fourth"], 3);
        input.get_mut("@drive/A/fourth").unwrap().owner = Some(3);
        input
            .get_mut("@drive/A/second")
            .unwrap()
            .candidates
            .insert(2);

        // Better global totals are possible by moving a drive in B, but its owners are healthy.
        assert_eq!(spread(&input), plan);
        assert_eq!(plan["@drive/B/first"], 1);
        assert_eq!(plan["@drive/B/second"], 2);
        assert_eq!(plan["A"], 3);
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn ordinary_drive_spread_resumes_after_reclaim_pair_is_removed() {
        let rows = [
            ("@drive/A/source", &[1, 2, 3][..], Some(1)),
            ("@drive/A/destination", &[1, 2, 3][..], Some(2)),
            ("@drive/A/other", &[1, 2, 3][..], Some(3)),
        ];
        let mut input = libraries(&rows);
        let active = with_reclaim_pairs(
            libraries(&rows),
            [("@drive/A/source".into(), "@drive/A/destination".into())],
        );
        assert_eq!(active["@drive/A/source"], active["@drive/A/destination"]);
        assert_eq!(active["@drive/A/other"], 3);
        for (id, scope) in &mut input {
            scope.owner = Some(active[id]);
        }
        let ordinary = with_reclaim_pairs(input, []);
        assert_ne!(
            ordinary["@drive/A/source"],
            ordinary["@drive/A/destination"]
        );
        assert_eq!(ordinary["@drive/A/other"], 3);
    }

    #[test]
    fn unchanged_inputs_reuse_the_plan_and_candidate_owner_and_pair_changes_recompute() {
        let mut cache = Plan::default();
        let rows = [
            ("@drive/A/source", &[1, 2][..], Some(1)),
            ("@drive/A/destination", &[1, 2][..], Some(2)),
        ];
        let mut input = libraries(&rows);
        let source = "@drive/A/source";
        let destination = "@drive/A/destination";
        let plan = cache.resolve(input.clone(), vec![]);
        let same_plan_address = std::ptr::from_ref(&plan[source]);
        assert_eq!(plan[source], 1);
        assert_eq!(plan[destination], 2);
        assert_eq!(
            std::ptr::from_ref(&cache.resolve(input.clone(), vec![])[source]),
            same_plan_address
        );

        input.get_mut(source).unwrap().candidates.remove(&1);
        let plan = cache.resolve(input.clone(), vec![]);
        assert_eq!(plan[source], 2);
        assert_eq!(plan[destination], 1);

        input.get_mut(source).unwrap().candidates.insert(1);
        input.get_mut(source).unwrap().owner = Some(2);
        input.get_mut(destination).unwrap().owner = Some(1);
        let plan = cache.resolve(input.clone(), vec![]);
        assert_eq!(plan[source], 2);
        assert_eq!(plan[destination], 1);
        input.get_mut(source).unwrap().owner = Some(1);
        input.get_mut(destination).unwrap().owner = Some(2);
        let plan = cache.resolve(input.clone(), vec![]);
        assert_eq!(plan[source], 1);
        assert_eq!(plan[destination], 2);

        let plan = cache.resolve(input.clone(), vec![(source.into(), destination.into())]);
        assert_eq!(plan[source], plan[destination]);
        let plan = cache.resolve(input, vec![]);
        assert_eq!(plan[source], 1);
        assert_eq!(plan[destination], 2);
    }

    #[test]
    fn two_libraries_spread_and_keep_one_healthy_owner() {
        let plan = spread(&libraries(&[
            ("a", &[1, 2, 3], Some(2)),
            ("b", &[1, 2, 3], Some(2)),
        ]));
        assert_ne!(plan["a"], plan["b"]);
        assert_eq!(plan.values().filter(|node| **node == 2).count(), 1);
    }

    #[test]
    fn a_balanced_healthy_assignment_does_not_move() {
        let plan = spread(&libraries(&[
            ("a", &[1, 2, 3], Some(3)),
            ("b", &[1, 2, 3], Some(2)),
        ]));
        assert_eq!(plan, BTreeMap::from([("a".into(), 3), ("b".into(), 2)]));
    }

    #[test]
    fn failed_paths_allow_multiple_libraries_on_the_only_healthy_node() {
        let plan = spread(&libraries(&[
            ("a", &[2], Some(1)),
            ("b", &[2], Some(2)),
            ("offline", &[], None),
        ]));
        assert_eq!(plan, BTreeMap::from([("a".into(), 2), ("b".into(), 2)]));
    }

    #[test]
    fn constraints_are_matched_without_greedy_collisions() {
        let plan = spread(&libraries(&[
            ("a", &[1, 2], Some(1)),
            ("b", &[2, 3], Some(2)),
            ("c", &[1, 2], Some(1)),
        ]));
        assert_eq!(plan.values().copied().collect::<BTreeSet<_>>().len(), 3);
        assert_eq!(plan["b"], 3);
    }

    #[test]
    fn more_libraries_than_nodes_are_balanced_with_minimal_moves() {
        let rows: Vec<_> = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(|id| (id, &[1, 2][..], Some(1)))
            .collect();
        let plan = spread(&libraries(&rows));
        let moved = plan.values().filter(|node| **node == 2).count();
        assert_eq!(moved, 2);
    }

    #[test]
    fn restoring_a_candidate_spreads_once_then_stays_put() {
        let mut input = libraries(&[("a", &[1, 2], Some(1)), ("b", &[1, 2], Some(1))]);
        let first = spread(&input);
        assert_ne!(first["a"], first["b"]);
        for (id, library) in &mut input {
            library.owner = Some(first[id]);
        }
        assert_eq!(spread(&input), first);
    }

    #[test]
    fn serial_and_node_order_make_the_same_input_repeatable() {
        let input = libraries(&[("b", &[9, 4, 2], None), ("a", &[4, 9, 2], None)]);
        let plan = spread(&input);
        assert_eq!(plan.values().copied().collect::<BTreeSet<_>>().len(), 2);
        for _ in 0..10 {
            assert_eq!(spread(&input), plan);
        }
    }

    #[test]
    fn every_small_candidate_graph_matches_the_exhaustive_optimum() {
        for mask in 0_u16..512 {
            let mut input = BTreeMap::new();
            for (i, id) in ["a", "b", "c"].iter().enumerate() {
                input.insert(
                    (*id).into(),
                    Library {
                        candidates: (1..=3)
                            .filter(|node| mask & (1 << (i * 3 + *node as usize - 1)) != 0)
                            .collect(),
                        owner: Some([1, 2, 1][i]),
                    },
                );
            }
            let weight = input.values().filter(|l| !l.candidates.is_empty()).count() + 1;
            let score = |plan: &BTreeMap<String, u64>| {
                let mut load = [0_usize; 3];
                let mut moves = 0;
                for (id, node) in plan {
                    load[*node as usize - 1] += 1;
                    moves += usize::from(input[id].owner != Some(*node));
                }
                load.iter().map(|n| n * n).sum::<usize>() * weight + moves
            };
            let plan = spread(&input);
            let mut best = usize::MAX;
            for a in 0..=3 {
                for b in 0..=3 {
                    for c in 0..=3 {
                        let candidate: BTreeMap<_, _> = ["a", "b", "c"]
                            .into_iter()
                            .zip([a, b, c])
                            .filter(|(_, node)| *node != 0)
                            .map(|(id, node)| (id.into(), node))
                            .collect();
                        if input.iter().all(|(id, l)| match candidate.get(id) {
                            Some(node) => l.candidates.contains(node),
                            None => l.candidates.is_empty(),
                        }) {
                            best = best.min(score(&candidate));
                        }
                    }
                }
            }
            assert_eq!(score(&plan), best, "candidate graph {mask}");
        }
    }
}
