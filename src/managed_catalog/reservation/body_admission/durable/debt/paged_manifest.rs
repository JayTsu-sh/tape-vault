//! Versioned paged evidence for a sealed v3 group. The exact manifest version
//! determines whether pages are required or an optional legacy companion.
use super::*;

const MEMBERS_PER_PAGE: usize = 4;
const MAX_PAGES: usize = super::super::super::MAX_PAGED_GROUP_FILES.div_ceil(MEMBERS_PER_PAGE);
const PAGE_DOMAIN: &[u8] = b"tape-rs/deferred-group-page/1";
const ROOT_DOMAIN: &[u8] = b"tape-rs/deferred-group-root/1";
const MANIFEST_HEADER: usize = 67;
const MANIFEST_MEMBER: usize = 56;
const PAGE_HEADER: usize = 71;
const PAGE_MEMBER: usize = MANIFEST_MEMBER + 28;

pub(super) type Rows = Vec<(Vec<u8>, Vec<u8>)>;

fn prefix(group_key: &[u8]) -> Vec<u8> {
    let mut key = group_key.to_vec();
    key.push(b'p');
    key
}

fn root_key(group_key: &[u8]) -> Vec<u8> {
    let mut key = prefix(group_key);
    key.push(0);
    key
}

fn page_key(group_key: &[u8], ordinal: u16) -> Vec<u8> {
    let mut key = prefix(group_key);
    key.push(1);
    key.extend_from_slice(&ordinal.to_be_bytes());
    key
}

fn sealed_value(domain: &[u8], key: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut value = Sha256::new()
        .chain_update(domain)
        .chain_update(key)
        .chain_update(payload)
        .finalize()
        .to_vec();
    value.extend_from_slice(payload);
    value
}

/// Encode the same physical members as the legacy v3 manifest, including
/// exact ordinal, record range, actual valid bytes and encoded debt budget.
/// The chain root binds the manifest digest as well as every page in order.
pub(super) fn encode(
    key: &[u8],
    manifest: &[u8],
    members: &[(&BodyAppendAdmission, usize)],
) -> Result<Rows> {
    let invalid = || CatalogError::Invalid("分页正文组清单与原始成员不同或超出预算");
    let (first, _) = members.first().ok_or_else(invalid)?;
    let (last, _) = members.last().ok_or_else(invalid)?;
    let count = members.len();
    if count
        > if matches!(
            manifest.get(32),
            Some(&AUTHORITATIVE_GROUP_MANIFEST | &PAGED_REGISTRATION_MANIFEST)
        ) {
            super::super::super::MAX_PAGED_GROUP_FILES
        } else {
            super::super::super::MAX_DEFERRED_GROUP_FILES
        }
        || manifest.len() != MANIFEST_HEADER + count * MANIFEST_MEMBER
        || !matches!(
            manifest[32],
            LEGACY_GROUP_MANIFEST
                | REQUIRED_PAGES_GROUP_MANIFEST
                | AUTHORITATIVE_GROUP_MANIFEST
                | PAGED_REGISTRATION_MANIFEST
        )
        || u16::from_be_bytes(manifest[33..35].try_into().expect("fixed count")) as usize != count
    {
        return Err(invalid());
    }
    let mut total_bytes = 0u64;
    let mut total_debt = 0usize;
    let mut pages = Vec::with_capacity(count.div_ceil(MEMBERS_PER_PAGE));
    let mut previous = [0; 32];
    for (ordinal, page) in members.chunks(MEMBERS_PER_PAGE).enumerate() {
        let first_member = ordinal * MEMBERS_PER_PAGE;
        let mut payload = vec![1];
        payload.extend_from_slice(&(ordinal as u16).to_be_bytes());
        payload.extend_from_slice(&(first_member as u16).to_be_bytes());
        payload.extend_from_slice(&(page.len() as u16).to_be_bytes());
        payload.extend_from_slice(&previous);
        for (offset, (admission, debt_bytes)) in page.iter().enumerate() {
            let original = &admission.original;
            let start = MANIFEST_HEADER + (first_member + offset) * MANIFEST_MEMBER;
            let entry = &manifest[start..start + MANIFEST_MEMBER];
            if entry[..8] != original.request_epoch.to_be_bytes()
                || entry[8..24] != *original.operation_id.as_bytes()
                || !(34..=MAX_VALUE_BYTES).contains(debt_bytes)
            {
                return Err(invalid());
            }
            total_bytes = total_bytes
                .checked_add(original.expected_size)
                .ok_or_else(invalid)?;
            total_debt = total_debt.checked_add(*debt_bytes).ok_or_else(invalid)?;
            payload.extend_from_slice(entry);
            payload.extend_from_slice(&admission.start_block.to_be_bytes());
            payload.extend_from_slice(&admission.end_block.to_be_bytes());
            payload.extend_from_slice(&original.expected_size.to_be_bytes());
            payload.extend_from_slice(&(*debt_bytes as u32).to_be_bytes());
        }
        let page_key = page_key(key, ordinal as u16);
        let value = sealed_value(PAGE_DOMAIN, &page_key, &payload);
        previous.copy_from_slice(&value[..32]);
        pages.push((page_key, value));
    }
    if count > 1 && total_bytes > super::super::super::MAX_DEFERRED_GROUP_BYTES {
        return Err(invalid());
    }
    require_group_debt_budget(total_debt)?;
    let mut payload = vec![1];
    payload.extend_from_slice(&(count as u16).to_be_bytes());
    payload.extend_from_slice(&(pages.len() as u16).to_be_bytes());
    payload.extend_from_slice(&first.start_block.to_be_bytes());
    payload.extend_from_slice(&last.end_block.to_be_bytes());
    payload.extend_from_slice(&total_bytes.to_be_bytes());
    payload.extend_from_slice(&(total_debt as u64).to_be_bytes());
    payload.extend_from_slice(&Sha256::digest(manifest));
    payload.extend_from_slice(&previous);
    let root_key = root_key(key);
    let root = sealed_value(ROOT_DOMAIN, &root_key, &payload);
    let mut rows = vec![(root_key, root)];
    rows.extend(pages);
    Ok(rows)
}

/// A staged prefix has no exact manifest key. Existing readers reject it,
/// including v4 readers from before staging was introduced. The first row
/// commits the entire intended page chain and prevents changing the group
/// while writing later pages. Accept only the exact contiguous prefix.
pub(super) async fn require_staged_prefix_at(
    tr: &Transaction,
    key: &[u8],
    expected: &Rows,
) -> Result<usize> {
    let rows = read_page(tr, key, None, MAX_PAGES + 2, false).await?;
    if rows.next.is_some()
        || rows.items.len() > expected.len()
        || rows.items != expected[..rows.items.len()]
    {
        return Err(CatalogError::Corrupt("原分页正文组暂存根或成员页不同"));
    }
    Ok(rows.items.len())
}

/// Read the manifest and pages in one bounded conflict-protected range. The
/// exact manifest key sorts before every page. Missing only the manifest key
/// is corruption, whereas an empty range is the old singleton protocol.
pub(super) async fn read_group_at(tr: &Transaction, key: &[u8]) -> Result<Option<(Vec<u8>, Rows)>> {
    let rows = read_page(tr, key, None, MAX_PAGES + 2, false).await?;
    if rows.next.is_some() {
        return Err(CatalogError::Corrupt("分页正文组清单记录数超限"));
    }
    let mut rows = rows.items.into_iter();
    let Some((original, manifest)) = rows.next() else {
        return Ok(None);
    };
    if original != key {
        return Err(CatalogError::Corrupt("分页正文组缺少原成员清单"));
    }
    Ok(Some((manifest, rows.collect())))
}

fn require_page(
    key: &[u8],
    ordinal: usize,
    members: usize,
    previous: [u8; 32],
    row: &(Vec<u8>, Vec<u8>),
) -> Result<()> {
    let (key_bytes, value) = row;
    let first = ordinal * MEMBERS_PER_PAGE;
    if *key_bytes != page_key(key, ordinal as u16)
        || value.len() != PAGE_HEADER + members * PAGE_MEMBER
        || value[32] != 1
        || value[33..35] != (ordinal as u16).to_be_bytes()
        || value[35..37] != (first as u16).to_be_bytes()
        || value[37..39] != (members as u16).to_be_bytes()
        || value[39..71] != previous
        || *value != sealed_value(PAGE_DOMAIN, key_bytes, &value[32..])
    {
        return Err(CatalogError::Corrupt("分页正文组成员页不同"));
    }
    Ok(())
}

/// Authenticate an unsealed prefix for read-only recovery of the original
/// reservations. The page chain cannot certify persistence of the body, even
/// when every page is present. Missing or damaged rows are never repaired here.
pub(super) async fn require_unsealed_prefix_at(
    tr: &Transaction,
    key: &[u8],
    members: &[BodyAppendAdmission],
) -> Result<bool> {
    let rows = read_page(tr, key, None, MAX_PAGES + 2, false).await?;
    if rows.items.is_empty() || rows.items[0].0 == key {
        return Ok(false);
    }
    let invalid = || CatalogError::Corrupt("原分页正文组暂存根、成员页或预约不同");
    let first = members.first().ok_or_else(invalid)?;
    let last = members.last().ok_or_else(invalid)?;
    let count = members.len();
    let page_count = count.div_ceil(MEMBERS_PER_PAGE);
    let (root_key_bytes, root) = &rows.items[0];
    let total_bytes = members.iter().try_fold(0u64, |sum, member| {
        sum.checked_add(member.original.expected_size)
            .ok_or_else(invalid)
    })?;
    if !first.paged_group
        || rows.next.is_some()
        || rows.items.len() > page_count + 1
        || *root_key_bytes != root_key(key)
        || root.len() != 133
        || *root != sealed_value(ROOT_DOMAIN, root_key_bytes, &root[32..])
        || root[32] != 1
        || root[33..35] != (count as u16).to_be_bytes()
        || root[35..37] != (page_count as u16).to_be_bytes()
        || root[37..45] != first.start_block.to_be_bytes()
        || root[45..53] != last.end_block.to_be_bytes()
        || root[53..61] != total_bytes.to_be_bytes()
    {
        return Err(invalid());
    }
    let root_debt = read_u64(&root[61..69]);
    if !(count as u64 * 34..=count as u64 * MAX_VALUE_BYTES as u64).contains(&root_debt) {
        return Err(invalid());
    }
    require_group_debt_budget(root_debt as usize)?;
    let mut previous = [0; 32];
    let mut observed_debt = 0u64;
    let mut observed_members = 0;
    for (ordinal, row) in rows.items[1..].iter().enumerate() {
        let first = ordinal * MEMBERS_PER_PAGE;
        let group = &members[first..(first + MEMBERS_PER_PAGE).min(count)];
        require_page(key, ordinal, group.len(), previous, row)?;
        let page = &row.1;
        for (entry, member) in page[PAGE_HEADER..].chunks_exact(PAGE_MEMBER).zip(group) {
            let original = &member.original;
            if entry[..8] != original.request_epoch.to_be_bytes()
                || entry[8..24] != *original.operation_id.as_bytes()
                || entry[56..64] != member.start_block.to_be_bytes()
                || entry[64..72] != member.end_block.to_be_bytes()
                || entry[72..80] != original.expected_size.to_be_bytes()
            {
                return Err(invalid());
            }
            let bytes = u32::from_be_bytes(entry[80..84].try_into().expect("fixed debt"));
            if !(34..=MAX_VALUE_BYTES as u32).contains(&bytes) {
                return Err(invalid());
            }
            observed_debt += u64::from(bytes);
            observed_members += 1;
        }
        previous.copy_from_slice(&page[..32]);
    }
    let missing = (count - observed_members) as u64;
    if !(observed_debt + missing * 34..=observed_debt + missing * MAX_VALUE_BYTES as u64)
        .contains(&root_debt)
        || (missing == 0 && root[101..133] != previous)
    {
        return Err(invalid());
    }
    Ok(true)
}

/// The exact manifest key holds only the original digest, count, aggregate
/// and root seal. Membership is recovered exclusively from immutable pages.
pub(super) fn compact(manifest: &[u8], pages: &Rows) -> Result<Vec<u8>> {
    let mut value = manifest
        .get(..MANIFEST_HEADER)
        .ok_or(CatalogError::Incomplete)?
        .to_vec();
    let root = &pages.first().ok_or(CatalogError::Incomplete)?.1;
    value.extend_from_slice(root.get(..32).ok_or(CatalogError::Incomplete)?);
    Ok(value)
}

pub(super) fn expand(key: &[u8], compact_manifest: &[u8], pages: &Rows) -> Result<Vec<u8>> {
    let invalid = || CatalogError::Corrupt("分页正文组封存根或成员页不同");
    if compact_manifest.len() != MANIFEST_HEADER + 32 {
        return Err(invalid());
    }
    let count =
        u16::from_be_bytes(compact_manifest[33..35].try_into().expect("checked header")) as usize;
    let page_count = count.div_ceil(MEMBERS_PER_PAGE);
    if !(1..=super::super::super::MAX_PAGED_GROUP_FILES).contains(&count)
        || pages.len() != page_count + 1
    {
        return Err(invalid());
    }
    let (root_key_bytes, root) = &pages[0];
    if *root_key_bytes != root_key(key)
        || root.len() != 32 + 101
        || root[..32] != compact_manifest[MANIFEST_HEADER..]
        || *root != sealed_value(ROOT_DOMAIN, root_key_bytes, &root[32..])
    {
        return Err(invalid());
    }
    let mut manifest = compact_manifest[..MANIFEST_HEADER].to_vec();
    let mut previous = [0; 32];
    for (ordinal, row) in pages[1..].iter().enumerate() {
        let first = ordinal * MEMBERS_PER_PAGE;
        let members = (count - first).min(MEMBERS_PER_PAGE);
        require_page(key, ordinal, members, previous, row)?;
        let value = &row.1;
        for member in value[PAGE_HEADER..].chunks_exact(PAGE_MEMBER) {
            manifest.extend_from_slice(&member[..MANIFEST_MEMBER]);
        }
        previous.copy_from_slice(&value[..32]);
    }
    let digest: [u8; 32] = Sha256::digest(&manifest).into();
    if root[101..133] != previous || root[69..101] != digest {
        return Err(invalid());
    }
    Ok(manifest)
}
