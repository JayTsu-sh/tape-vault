//! Isolated experiment: immutable new-file mutations under one visibility marker.
//! Projected rows only exist in an uncommitted reader transaction. No public
//! service entry, live canonical writes, implicit parents, overwrite or replicas.
//! Post-marker materialization is confined to a versioned shadow key space.
use super::*;
mod materialization;
type Rows = Vec<(Vec<u8>, Vec<u8>)>;
const SUBTYPE: u8 = 24;
const MAX_PAGE_BYTES: usize = 64 * 1024;
const MAX_MEMBER_ROWS: usize = 16;
const ROOT_DOMAIN: &[u8] = b"tape-rs/deferred-directory-root/1";
const PAGE_DOMAIN: &[u8] = b"tape-rs/deferred-directory-page/1";
const MARKER_DOMAIN: &[u8] = b"tape-rs/deferred-directory-marker/1";

fn prefix(leader: &ActiveFileIntent) -> Vec<u8> {
    super::super::record_key_for(leader, SUBTYPE)
}
fn root_key(leader: &ActiveFileIntent) -> Vec<u8> {
    [prefix(leader).as_slice(), b"r"].concat()
}
fn marker_key(leader: &ActiveFileIntent) -> Vec<u8> {
    [prefix(leader).as_slice(), b"m"].concat()
}
fn page_prefix(leader: &ActiveFileIntent) -> Vec<u8> {
    [prefix(leader).as_slice(), b"p"].concat()
}
fn page_key(leader: &ActiveFileIntent, ordinal: usize) -> Vec<u8> {
    [
        page_prefix(leader).as_slice(),
        &(ordinal as u16).to_be_bytes(),
    ]
    .concat()
}
fn seal(domain: &[u8], key: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut raw = Sha256::new()
        .chain_update(domain)
        .chain_update(key)
        .chain_update(payload)
        .finalize()
        .to_vec();
    raw.extend_from_slice(payload);
    raw
}
fn open<'a>(domain: &[u8], key: &[u8], raw: &'a [u8]) -> Result<&'a [u8]> {
    if raw.len() < 32 || raw != seal(domain, key, &raw[32..]) {
        return Err(CatalogError::Corrupt("实验分页目录封印不同"));
    }
    Ok(&raw[32..])
}
fn encode_page(leader: &ActiveFileIntent, ordinal: usize, rows: &Rows) -> Result<Vec<u8>> {
    if rows.is_empty()
        || rows.len() > MAX_MEMBER_ROWS
        || rows.windows(2).any(|pair| pair[0].0 >= pair[1].0)
    {
        return Err(CatalogError::Invalid("实验分页目录成员原键数或顺序无效"));
    }
    let mut bytes = vec![1];
    bytes.extend_from_slice(
        &serde_json::to_vec(rows).map_err(|_| CatalogError::Invalid("实验分页目录编码失败"))?,
    );
    let raw = seal(PAGE_DOMAIN, &page_key(leader, ordinal), &bytes);
    if raw.len() > MAX_PAGE_BYTES {
        return Err(CatalogError::Invalid("实验分页目录单成员页超限"));
    }
    Ok(raw)
}
fn decode_page(leader: &ActiveFileIntent, ordinal: usize, raw: &[u8]) -> Result<Rows> {
    let payload = open(PAGE_DOMAIN, &page_key(leader, ordinal), raw)?;
    if raw.len() > MAX_PAGE_BYTES || payload.first() != Some(&1) {
        return Err(CatalogError::Corrupt("实验分页目录成员页版本或长度不同"));
    }
    let rows: Rows = serde_json::from_slice(&payload[1..])
        .map_err(|_| CatalogError::Corrupt("实验分页目录成员页损坏"))?;
    if rows.is_empty() || raw != encode_page(leader, ordinal, &rows)? {
        return Err(CatalogError::Corrupt("实验分页目录成员页不同"));
    }
    Ok(rows)
}

struct Plan {
    root: Vec<u8>,
    pages: Vec<Vec<u8>>,
}

impl Plan {
    fn build(leader: &ActiveFileIntent, source: [u8; 32], pages: Vec<Vec<u8>>) -> Result<Self> {
        if pages.is_empty() || pages.len() > super::super::super::MAX_PAGED_GROUP_FILES {
            return Err(CatalogError::Invalid("实验分页目录成员数超限"));
        }
        let mut root = vec![1];
        root.extend_from_slice(&source);
        root.extend_from_slice(&(pages.len() as u16).to_be_bytes());
        for page in &pages {
            root.extend_from_slice(&Sha256::digest(page));
        }
        Ok(Self {
            root: seal(ROOT_DOMAIN, &root_key(leader), &root),
            pages,
        })
    }

    async fn staged_at(tr: &Transaction, leader: &ActiveFileIntent) -> Result<Option<Self>> {
        let Some(root) = tr.get(&root_key(leader), false).await? else {
            if !read_page(tr, &page_prefix(leader), None, 1, false)
                .await?
                .items
                .is_empty()
            {
                return Err(CatalogError::Corrupt("实验分页目录缺少原根"));
            }
            return Ok(None);
        };
        let payload = open(ROOT_DOMAIN, &root_key(leader), &root)?;
        let invalid = || CatalogError::Corrupt("实验分页目录原根无效");
        if payload.len() < 35 || payload[0] != 1 {
            return Err(invalid());
        }
        let count = u16::from_be_bytes(payload[33..35].try_into().expect("checked root")) as usize;
        if count == 0
            || count > super::super::super::MAX_PAGED_GROUP_FILES
            || payload.len() != 35 + 32 * count
        {
            return Err(invalid());
        }
        let rows = read_page(
            tr,
            &page_prefix(leader),
            None,
            super::super::super::MAX_PAGED_GROUP_FILES + 1,
            false,
        )
        .await?;
        if rows.next.is_some() || rows.items.len() > count {
            return Err(invalid());
        }
        let mut pages = Vec::with_capacity(rows.items.len());
        for (ordinal, (key, value)) in rows.items.into_iter().enumerate() {
            if key != page_key(leader, ordinal)
                || Sha256::digest(&value)[..] != payload[35 + ordinal * 32..35 + (ordinal + 1) * 32]
            {
                return Err(invalid());
            }
            decode_page(leader, ordinal, &value)?;
            pages.push(value);
        }
        Ok(Some(Self {
            root: root.to_vec(),
            pages,
        }))
    }

    fn marker(&self, leader: &ActiveFileIntent) -> Vec<u8> {
        seal(MARKER_DOMAIN, &marker_key(leader), &self.root)
    }
}

/// Use the existing publication checks, including original claims, target
/// baseline, current writer and immutable proof/digest/layout checks. Captured
/// mutations are never applied to the transaction that validates the marker.
async fn prepare_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: crate::scsi::reservation::ReservationKey,
) -> Result<Plan> {
    let members = load_ordered_group(tr, leader)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if members
        .iter()
        .any(|(proof, _)| !proof.admission.paged_visibility)
    {
        return Err(CatalogError::Invalid("实验分页目录需要原 v9 准入"));
    }
    let admissions = members
        .iter()
        .map(|(proof, _)| &proof.admission)
        .collect::<Vec<_>>();
    super::super::super::require_exact_group_at(tr, &admissions).await?;
    let refs = members
        .iter()
        .map(|(proof, debt)| (proof, debt))
        .collect::<Vec<_>>();
    let source = ordered_source_proof(&refs)?;
    let mut pages = Vec::with_capacity(members.len());
    let mut keys = std::collections::HashSet::new();
    for (ordinal, (proof, debt)) in members.iter().enumerate() {
        let attributes = NodeAttributes::from_file(&debt.file)?;
        let mut rows = Rows::new();
        if debt
            .publish_single_at(
                proof,
                tr,
                &attributes,
                Some((route, epoch, reservation)),
                Some(&mut rows),
            )
            .await?
            != PublishOutcome::Applied(1)
        {
            return Err(CatalogError::Incomplete);
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        if rows.iter().any(|(key, _)| !keys.insert(key.clone())) {
            return Err(CatalogError::Invalid("实验分页目录成员变更键冲突"));
        }
        pages.push(encode_page(leader, ordinal, &rows)?);
    }
    Plan::build(leader, source, pages)
}

impl ManagedCatalog {
    pub(in crate::managed_catalog) fn fixture_directory_overlay_page_key(
        &self,
        leader: &ActiveFileIntent,
        ordinal: usize,
    ) -> Vec<u8> {
        page_key(leader, ordinal)
    }

    pub(in crate::managed_catalog) async fn fixture_stage_directory_overlay(
        &self,
        leader: &ActiveFileIntent,
        count: usize,
        lose_reply: bool,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let members = load_ordered_group(&tr, leader)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let first = &members[0].0.admission;
        if !first.paged_visibility {
            return Err(CatalogError::Invalid("实验分页目录需要原 v9 准入"));
        }
        let route = first.route;
        let epoch = first.original.owner_epoch;
        let reservation = first.reservation;
        drop(tr);
        for (_, debt) in &members {
            self.upload_attributes(leader.namespace, &NodeAttributes::from_file(&debt.file)?)
                .await?;
        }
        // One immutable member page per transaction. Each iteration revalidates
        // the entire bounded original group; no physical command in retry.
        for ordinal in 0..count {
            self.db
                .run(|tr, _| async move {
                    tr.set_option(foundationdb::options::TransactionOption::Timeout(4000))?;
                    tr.set_option(foundationdb::options::TransactionOption::RetryLimit(3))?;
                    let result = async {
                        let plan = prepare_at(&tr, leader, route, epoch, reservation).await?;
                        if count > plan.pages.len() {
                            return Err(CatalogError::Invalid("实验分页目录页数超限"));
                        }
                        if tr.get(&marker_key(leader), false).await?.is_some() {
                            return Err(CatalogError::Incomplete);
                        }
                        let staged = Plan::staged_at(&tr, leader).await?;
                        let saved = if let Some(staged) = staged {
                            if staged.root != plan.root
                                || staged.pages.is_empty()
                                || staged.pages != plan.pages[..staged.pages.len()]
                                || staged.pages.len() < ordinal
                            {
                                return Err(CatalogError::Corrupt("实验分页目录原暂存前缀不同"));
                            }
                            staged.pages.len()
                        } else {
                            if ordinal != 0 {
                                return Err(CatalogError::Incomplete);
                            }
                            0
                        };
                        if saved == 0 {
                            tr.set(&root_key(leader), &plan.root);
                        }
                        if saved == ordinal {
                            tr.set(&page_key(leader, ordinal), &plan.pages[ordinal]);
                        }
                        Ok(())
                    }
                    .await;
                    requests::retry_result(result)
                })
                .await??;
        }
        if lose_reply {
            return Err(CatalogError::Client(foundationdb::FdbError::from_code(
                1021,
            )));
        }
        Ok(())
    }

    pub(in crate::managed_catalog) async fn fixture_activate_directory_overlay(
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
                let result = async {
                    let plan = prepare_at(&tr, leader, route, epoch, reservation).await?;
                    let staged = Plan::staged_at(&tr, leader)
                        .await?
                        .ok_or(CatalogError::Incomplete)?;
                    if let Some(done) = materialization::completed_at(&tr, leader, &staged).await? {
                        if done.root != plan.root || done.pages != plan.pages {
                            return Err(CatalogError::Corrupt("实验分页目录原物化终态不同"));
                        }
                        return Ok(());
                    }
                    if staged.root != plan.root || staged.pages != plan.pages {
                        return Err(CatalogError::Incomplete);
                    }
                    let key = marker_key(leader);
                    let value = plan.marker(leader);
                    if let Some(saved) = tr.get(&key, false).await? {
                        if saved.as_ref() != value {
                            return Err(CatalogError::Corrupt("实验分页目录标记不同"));
                        }
                    } else {
                        materialization::require_no_orphan_at(&tr, leader).await?;
                        tr.set(&key, &value);
                        namespace_visibility::publish(&tr, leader.namespace);
                    }
                    Ok(())
                }
                .await;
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
}

/// Only the isolated snapshot resolver calls this. Its transaction is never
/// committed. Both the marker and its entire immutable bounded page chain
/// are selected at that transaction's read version.
pub(in crate::managed_catalog) async fn project_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
) -> Result<()> {
    let Some(marker) = tr.get(&marker_key(leader), false).await? else {
        materialization::require_no_orphan_at(tr, leader).await?;
        return Ok(());
    };
    let staged = Plan::staged_at(tr, leader)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let members = load_ordered_group(tr, leader)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if members
        .iter()
        .any(|(proof, _)| !proof.admission.paged_visibility)
    {
        return Err(CatalogError::Corrupt("实验分页目录原准入不同"));
    }
    let refs = members
        .iter()
        .map(|(proof, debt)| (proof, debt))
        .collect::<Vec<_>>();
    let pages = if let Some(done) = materialization::completed_at(tr, leader, &staged).await? {
        done.pages
    } else {
        staged.pages
    };
    let plan = Plan::build(leader, ordered_source_proof(&refs)?, pages)?;
    if plan.root != staged.root
        || marker.as_ref() != plan.marker(leader)
        || members.len() != plan.pages.len()
    {
        return Err(CatalogError::Corrupt("实验分页目录已发布标记或成员不同"));
    }
    let mut rows = Rows::new();
    for (ordinal, page) in plan.pages.iter().enumerate() {
        rows.extend(decode_page(leader, ordinal, page)?);
    }
    let mut keys = std::collections::HashSet::new();
    for (key, _) in &rows {
        if !keys.insert(key) || tr.get(key, false).await?.is_some() {
            return Err(CatalogError::Corrupt("实验分页目录原投影键冲突"));
        }
    }
    for (key, value) in &rows {
        tr.set(key, value);
    }
    Ok(())
}
