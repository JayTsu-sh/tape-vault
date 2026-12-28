//! Test-only canonical-row materialization in a versioned shadow key space.
//! The public canonical key space is untouched until a separate all-node
//! capability and migration protocol exists.
use super::*;

const MATERIALIZED_SUBTYPE: u8 = 25;
#[cfg(test)]
const PROGRESS_DOMAIN: &[u8] = b"tape-rs/deferred-directory-materialized-member/1";
#[cfg(test)]
const COMPLETE_DOMAIN: &[u8] = b"tape-rs/deferred-directory-materialized-group/1";

fn prefix(leader: &ActiveFileIntent) -> Vec<u8> {
    super::super::super::record_key_for(leader, MATERIALIZED_SUBTYPE)
}
#[cfg(test)]
fn progress_prefix(leader: &ActiveFileIntent) -> Vec<u8> {
    [prefix(leader).as_slice(), b"p"].concat()
}
#[cfg(test)]
fn progress_key(leader: &ActiveFileIntent, ordinal: usize) -> Vec<u8> {
    [
        progress_prefix(leader).as_slice(),
        &(ordinal as u16).to_be_bytes(),
    ]
    .concat()
}
#[cfg(test)]
fn rows_prefix(leader: &ActiveFileIntent) -> Vec<u8> {
    [prefix(leader).as_slice(), b"r"].concat()
}
#[cfg(test)]
fn member_prefix(leader: &ActiveFileIntent, ordinal: usize) -> Vec<u8> {
    [
        rows_prefix(leader).as_slice(),
        &(ordinal as u16).to_be_bytes(),
    ]
    .concat()
}
#[cfg(test)]
fn complete_key(leader: &ActiveFileIntent) -> Vec<u8> {
    [prefix(leader).as_slice(), b"m"].concat()
}
#[cfg(test)]
fn progress_value(leader: &ActiveFileIntent, ordinal: usize, root: &[u8], page: &[u8]) -> Vec<u8> {
    let payload = [
        Sha256::digest(root).as_slice(),
        Sha256::digest(page).as_slice(),
    ]
    .concat();
    seal(PROGRESS_DOMAIN, &progress_key(leader, ordinal), &payload)
}
#[cfg(test)]
fn complete_value(leader: &ActiveFileIntent, root: &[u8]) -> Vec<u8> {
    seal(COMPLETE_DOMAIN, &complete_key(leader), root)
}

#[cfg(test)]
async fn require_marker_at(tr: &Transaction, leader: &ActiveFileIntent, plan: &Plan) -> Result<()> {
    if tr.get(&marker_key(leader), false).await?.as_deref() != Some(plan.marker(leader).as_slice())
    {
        return Err(CatalogError::Incomplete);
    }
    Ok(())
}

#[cfg(test)]
async fn progress_at(tr: &Transaction, leader: &ActiveFileIntent, plan: &Plan) -> Result<usize> {
    let rows = read_page(
        tr,
        &progress_prefix(leader),
        None,
        super::super::super::super::MAX_PAGED_GROUP_FILES + 1,
        false,
    )
    .await?;
    if rows.next.is_some() || rows.items.len() > plan.pages.len() {
        return Err(CatalogError::Corrupt("实验分页目录物化进度超限"));
    }
    for (ordinal, (key, value)) in rows.items.iter().enumerate() {
        if *key != progress_key(leader, ordinal)
            || *value != progress_value(leader, ordinal, &plan.root, &plan.pages[ordinal])
        {
            return Err(CatalogError::Corrupt("实验分页目录物化进度不同"));
        }
    }
    Ok(rows.items.len())
}

/// Recheck every durable shadow member at the same read version as the
/// next progress commit. A previous iteration's successful replay cannot
/// authorize advancement after an intervening row change.
#[cfg(test)]
async fn require_shadow_prefix_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    plan: &Plan,
    progress: usize,
) -> Result<()> {
    let mut expected = Rows::new();
    for (ordinal, page) in plan.pages[..progress].iter().enumerate() {
        let prefix = member_prefix(leader, ordinal);
        for (key, value) in decode_page(leader, ordinal, page)? {
            expected.push(([prefix.as_slice(), key.as_slice()].concat(), value));
        }
    }
    let saved = read_page(tr, &rows_prefix(leader), None, expected.len().max(1), false).await?;
    if saved.next.is_some() || saved.items != expected {
        return Err(CatalogError::Corrupt("实验分页目录原物化前缀不同"));
    }
    Ok(())
}

/// Recover complete canonical key/value copies and authenticate every original
/// member page and progress row. The range is confined to this original group.
#[cfg(test)]
async fn materialized_plan_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    root: &[u8],
) -> Result<Plan> {
    let payload = open(ROOT_DOMAIN, &root_key(leader), root)?;
    let invalid = || CatalogError::Corrupt("实验分页目录物化原根不同");
    if payload.len() < 35 || payload[0] != 1 {
        return Err(invalid());
    }
    let count = u16::from_be_bytes(payload[33..35].try_into().expect("checked root")) as usize;
    if count == 0
        || count > super::super::super::super::MAX_PAGED_GROUP_FILES
        || payload.len() != 35 + 32 * count
    {
        return Err(invalid());
    }
    let prefix = rows_prefix(leader);
    let rows = read_page(tr, &prefix, None, count * MAX_MEMBER_ROWS, false).await?;
    if rows.next.is_some() {
        return Err(invalid());
    }
    let mut groups = vec![Rows::new(); count];
    let mut member_bytes = vec![0usize; count];
    for (key, value) in rows.items {
        let suffix = &key[prefix.len()..];
        if suffix.len() <= 2 {
            return Err(invalid());
        }
        let ordinal = u16::from_be_bytes(suffix[..2].try_into().expect("checked ordinal")) as usize;
        let member = groups.get_mut(ordinal).ok_or_else(invalid)?;
        // A canonical JSON page cannot be smaller than the raw key/value
        // bytes it represents. Reject excessive raw rows before re-encoding.
        let bytes = &mut member_bytes[ordinal];
        *bytes = bytes
            .checked_add(suffix.len() - 2)
            .and_then(|size| size.checked_add(value.len()))
            .ok_or_else(invalid)?;
        if member.len() == MAX_MEMBER_ROWS || *bytes > MAX_PAGE_BYTES {
            return Err(invalid());
        }
        member.push((suffix[2..].to_vec(), value));
    }
    let pages = groups
        .iter()
        .enumerate()
        .map(|(ordinal, rows)| encode_page(leader, ordinal, rows))
        .collect::<Result<Vec<_>>>()?;
    let plan = Plan::build(
        leader,
        payload[1..33].try_into().expect("fixed source"),
        pages,
    )?;
    if plan.root != root || progress_at(tr, leader, &plan).await? != count {
        return Err(invalid());
    }
    Ok(plan)
}

/// A completed marker is immutable. Until this exact state, readers select
/// the staged pages regardless of how many shadow members are materialized.
#[cfg(test)]
pub(super) async fn completed_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    staged: &Plan,
) -> Result<Option<Plan>> {
    let Some(completed) = tr.get(&complete_key(leader), false).await? else {
        return Ok(None);
    };
    if completed.as_ref() != complete_value(leader, &staged.root) || !staged.pages.is_empty() {
        return Err(CatalogError::Corrupt("实验分页目录物化终态不同"));
    }
    let plan = materialized_plan_at(tr, leader, &staged.root).await?;
    require_marker_at(tr, leader, &plan).await?;
    Ok(Some(plan))
}

pub(super) async fn require_no_orphan_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
) -> Result<()> {
    if !read_page(tr, &prefix(leader), None, 1, false)
        .await?
        .items
        .is_empty()
    {
        return Err(CatalogError::Corrupt("实验分页目录物化缺少原可见标记"));
    }
    Ok(())
}

#[cfg(test)]
async fn prepare_finish_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: crate::scsi::reservation::ReservationKey,
) -> Result<()> {
    let plan = prepare_at(tr, leader, route, epoch, reservation).await?;
    require_marker_at(tr, leader, &plan).await?;
    let staged = Plan::staged_at(tr, leader)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if let Some(done) = completed_at(tr, leader, &staged).await? {
        if done.root != plan.root || done.pages != plan.pages {
            return Err(CatalogError::Corrupt("实验分页目录物化原终态不同"));
        }
        return Ok(());
    }
    if staged.root != plan.root
        || staged.pages != plan.pages
        || progress_at(tr, leader, &plan).await? != plan.pages.len()
    {
        return Err(CatalogError::Incomplete);
    }
    let materialized = materialized_plan_at(tr, leader, &plan.root).await?;
    if materialized.pages != plan.pages {
        return Err(CatalogError::Corrupt("实验分页目录原物化内容不同"));
    }
    // Only the experimental staged page values are retired.
    // Original root, publication marker, progress, and immutable
    // shadow canonical rows remain the durable authority.
    tr.set(&complete_key(leader), &complete_value(leader, &plan.root));
    let prefix = page_prefix(leader);
    tr.clear_range(&prefix, &prefix_end(&prefix));
    Ok(())
}

#[cfg(test)]
impl ManagedCatalog {
    pub(in crate::managed_catalog) async fn fixture_directory_materialization_state(
        &self,
        leader: &ActiveFileIntent,
    ) -> Result<(usize, bool, usize, Vec<u8>)> {
        let tr = self.db.create_trx()?;
        let staged = Plan::staged_at(&tr, leader)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let marker = tr
            .get(&marker_key(leader), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let completed = tr.get(&complete_key(leader), false).await?.is_some();
        let progress = read_page(
            &tr,
            &progress_prefix(leader),
            None,
            super::super::super::super::MAX_PAGED_GROUP_FILES + 1,
            false,
        )
        .await?;
        Ok((
            progress.items.len(),
            completed,
            staged.pages.len(),
            marker.to_vec(),
        ))
    }

    pub(in crate::managed_catalog) async fn fixture_materialize_directory_overlay(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
        count: usize,
        lose_reply: bool,
    ) -> Result<()> {
        self.fixture_materialize_directory_overlay_after_member(
            leader,
            route,
            epoch,
            reservation,
            count,
            lose_reply,
            |_| async { Ok(()) },
        )
        .await
    }

    pub(in crate::managed_catalog) async fn fixture_materialize_directory_overlay_after_member<
        F,
        Fut,
    >(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
        count: usize,
        lose_reply: bool,
        mut after_member: F,
    ) -> Result<()>
    where
        F: FnMut(usize) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        for ordinal in 0..count {
            self.db
                .run(|tr, _| async move {
                    tr.set_option(foundationdb::options::TransactionOption::Timeout(4000))?;
                    tr.set_option(foundationdb::options::TransactionOption::RetryLimit(3))?;
                    let result = async {
                        typed::require_untyped_at(&tr, leader).await?;
                        let plan = prepare_at(&tr, leader, route, epoch, reservation).await?;
                        if count > plan.pages.len() {
                            return Err(CatalogError::Invalid("实验分页目录物化成员数超限"));
                        }
                        require_marker_at(&tr, leader, &plan).await?;
                        let staged = Plan::staged_at(&tr, leader)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        if let Some(done) = completed_at(&tr, leader, &staged).await? {
                            if done.root != plan.root || done.pages != plan.pages {
                                return Err(CatalogError::Corrupt("实验分页目录物化原终态不同"));
                            }
                            return Ok(());
                        }
                        if staged.root != plan.root || staged.pages != plan.pages {
                            return Err(CatalogError::Incomplete);
                        }
                        let progress = progress_at(&tr, leader, &plan).await?;
                        require_shadow_prefix_at(&tr, leader, &plan, progress).await?;
                        if ordinal >= progress {
                            if ordinal != progress {
                                return Err(CatalogError::Corrupt("实验分页目录物化成员序号不同"));
                            }
                            let expected = decode_page(leader, ordinal, &plan.pages[ordinal])?;
                            let prefix = member_prefix(leader, ordinal);
                            for (key, value) in expected {
                                tr.set(&[prefix.as_slice(), key.as_slice()].concat(), &value);
                            }
                            tr.set(
                                &progress_key(leader, ordinal),
                                &progress_value(leader, ordinal, &plan.root, &plan.pages[ordinal]),
                            );
                        }
                        Ok(())
                    }
                    .await;
                    requests::retry_result(result)
                })
                .await??;
            after_member(ordinal).await?;
        }
        if lose_reply {
            return Err(CatalogError::Client(foundationdb::FdbError::from_code(
                1021,
            )));
        }
        Ok(())
    }

    pub(in crate::managed_catalog) async fn fixture_finish_directory_materialization(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
        lose_reply: bool,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                tr.set_option(foundationdb::options::TransactionOption::Timeout(4000))?;
                tr.set_option(foundationdb::options::TransactionOption::RetryLimit(3))?;
                let result = prepare_finish_at(&tr, leader, route, epoch, reservation).await;
                requests::retry_result(result)
            })
            .await??;
        if lose_reply {
            return Err(CatalogError::Client(foundationdb::FdbError::from_code(
                1021,
            )));
        }
        Ok(())
    }

    /// Single-attempt test seam: acquire the pre-switch read version only
    /// after the expensive final validation, immediately before committing.
    pub(in crate::managed_catalog) async fn fixture_finish_directory_materialization_pinned(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
        lose_reply: bool,
        pinned: &mut Option<(i64, std::time::Instant)>,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        tr.set_option(foundationdb::options::TransactionOption::Timeout(4000))?;
        tr.set_option(foundationdb::options::TransactionOption::RetryLimit(3))?;
        prepare_finish_at(&tr, leader, route, epoch, reservation).await?;
        let old = self.db.create_trx()?;
        let started = std::time::Instant::now();
        let version = old.get_read_version().await?;
        drop(old);
        *pinned = Some((version, started));
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        if lose_reply {
            return Err(CatalogError::Client(foundationdb::FdbError::from_code(
                1021,
            )));
        }
        Ok(())
    }

    pub(in crate::managed_catalog) fn fixture_directory_shadow_key(
        &self,
        leader: &ActiveFileIntent,
        ordinal: usize,
        canonical_key: &[u8],
    ) -> Vec<u8> {
        [member_prefix(leader, ordinal).as_slice(), canonical_key].concat()
    }

    pub(in crate::managed_catalog) async fn fixture_directory_materialized_row_key(
        &self,
        leader: &ActiveFileIntent,
        ordinal: usize,
    ) -> Result<Vec<u8>> {
        let tr = self.db.create_trx()?;
        let rows = read_page(&tr, &member_prefix(leader, ordinal), None, 1, false).await?;
        rows.items
            .into_iter()
            .next()
            .map(|(key, _)| key)
            .ok_or(CatalogError::Incomplete)
    }
}
