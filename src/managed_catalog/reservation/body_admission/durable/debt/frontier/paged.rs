//! Point-addressed original group phases. The original manifest, Q records and
//! typed marker remain authoritative; this head does not grant device WRITE.
use super::*;
use crate::error::{Result as TapeResult, TapeError};

const SUBTYPE: u8 = 28;
const DOMAIN: &[u8] = b"tape-rs/paged-append-frontier/1";
const MAX_RECORD: usize = 16 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    epoch: u64,
    operation: Uuid,
    admission: [u8; 32],
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct OriginalGroup {
    shared: bool,
    prior_shared: bool,
    session: Uuid,
    ordinal: u64,
    batch: Uuid,
    predecessor: [u8; 32],
    predecessor_source: [u8; 32],
    scope: [u8; 32],
    start: u64,
    end: u64,
    bytes: u64,
    prior_files: u64,
    prior_bytes: u64,
    members: Vec<Member>,
}

impl OriginalGroup {
    fn totals(&self) -> Result<(u64, u64)> {
        Ok((
            self.prior_files
                .checked_add(self.members.len() as u64)
                .ok_or_else(corrupt)?,
            self.prior_bytes
                .checked_add(self.bytes)
                .ok_or_else(corrupt)?,
        ))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberPoint {
    session: Uuid,
    ordinal: u64,
    position: u16,
    seed: [u8; 32],
    admission: [u8; 32],
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
enum Phase {
    Reserved,
    Registered {
        body: [u8; 32],
    },
    Published {
        body: [u8; 32],
        marker: [u8; 32],
        prefix: [u8; 32],
        source: [u8; 32],
    },
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Head {
    session: Uuid,
    ordinal: u64,
    seed: [u8; 32],
    phase: Phase,
    peaks: Vec<[u8; 32]>,
}

fn corrupt() -> CatalogError {
    CatalogError::Corrupt("分页追加前沿原组证据不同")
}
fn digest(raw: &[u8]) -> [u8; 32] {
    Sha256::digest(raw).into()
}
fn prefix(original: &ActiveFileIntent) -> Vec<u8> {
    [
        key(BODY_LAYOUT_KIND),
        original.namespace.as_bytes().to_vec(),
        vec![SUBTYPE],
        original.volume_id.as_bytes().to_vec(),
    ]
    .concat()
}
fn head_key(original: &ActiveFileIntent) -> Vec<u8> {
    [prefix(original).as_slice(), b"h"].concat()
}
fn phase_key(original: &ActiveFileIntent, head: &Head, tag: u8) -> Vec<u8> {
    [
        prefix(original).as_slice(),
        b"g",
        head.session.as_bytes(),
        &head.ordinal.to_be_bytes(),
        &[tag],
    ]
    .concat()
}
fn point_key(original: &ActiveFileIntent, member: &Member) -> Vec<u8> {
    [
        prefix(original).as_slice(),
        b"m",
        &member.epoch.to_be_bytes(),
        member.operation.as_bytes(),
    ]
    .concat()
}
fn seal(key: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = Sha256::new()
        .chain_update(DOMAIN)
        .chain_update(key)
        .chain_update(payload)
        .finalize()
        .to_vec();
    out.extend_from_slice(payload);
    out
}
fn encode<T: serde::Serialize>(key: &[u8], value: &T) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(value).map_err(|_| corrupt())?;
    if payload.len() > MAX_RECORD {
        return Err(CatalogError::Invalid("分页追加前沿记录超限"));
    }
    Ok(seal(key, &payload))
}
fn decode<T: serde::Serialize + serde::de::DeserializeOwned>(key: &[u8], raw: &[u8]) -> Result<T> {
    if !(33..=MAX_RECORD + 32).contains(&raw.len()) || seal(key, &raw[32..]) != raw {
        return Err(corrupt());
    }
    let value = serde_json::from_slice(&raw[32..]).map_err(|_| corrupt())?;
    if encode(key, &value)? != raw {
        return Err(corrupt());
    }
    Ok(value)
}
fn new_seed(
    admissions: &[&BodyAppendAdmission],
    session: Uuid,
    ordinal: u64,
    predecessor: [u8; 32],
    predecessor_source: [u8; 32],
    prior_files: u64,
    prior_bytes: u64,
    prior_shared: bool,
) -> Result<OriginalGroup> {
    validate_ordered_group(admissions)?;
    if admissions
        .iter()
        .any(|admission| !admission.paged_visibility)
    {
        return Err(corrupt());
    }
    let first = admissions[0];
    let scope = scope_for(first);
    let mut bytes = 0u64;
    let mut members = Vec::with_capacity(admissions.len());
    for admission in admissions {
        if scope_for(admission) != scope {
            return Err(corrupt());
        }
        bytes = bytes
            .checked_add(admission.original.expected_size)
            .ok_or_else(corrupt)?;
        members.push(Member {
            epoch: admission.original.request_epoch,
            operation: admission.original.operation_id,
            admission: digest(&admission.encode()),
        });
    }
    Ok(OriginalGroup {
        shared: false,
        prior_shared,
        session,
        ordinal,
        batch: first.batch,
        predecessor,
        predecessor_source,
        scope,
        start: first.start_block,
        end: admissions.last().unwrap().end_block,
        bytes,
        prior_files,
        prior_bytes,
        members,
    })
}
// A carry frontier of immutable perfect-subtree roots authenticates every
// published ordinal with at most 64 point reads, independent of session
// length. Its shape is fixed by the published group count, not input size.
fn published_count(head: &Head) -> Result<u64> {
    if matches!(head.phase, Phase::Published { .. }) {
        head.ordinal.checked_add(1).ok_or_else(corrupt)
    } else {
        Ok(head.ordinal)
    }
}

fn require_peaks(head: &Head) -> Result<()> {
    let count = published_count(head)?;
    let len = (u64::BITS - count.leading_zeros()) as usize;
    if head.peaks.len() != len
        || head
            .peaks
            .iter()
            .enumerate()
            .any(|(height, peak)| (count & (1u64 << height) == 0) != (*peak == [0; 32]))
    {
        return Err(corrupt());
    }
    Ok(())
}

fn membership_root(head: &Head) -> Result<[u8; 32]> {
    require_peaks(head)?;
    let mut hash = Sha256::new()
        .chain_update(b"tape-rs/paged-membership/1")
        .chain_update(head.session.as_bytes())
        .chain_update(published_count(head)?.to_be_bytes());
    for peak in &head.peaks {
        hash.update(peak);
    }
    Ok(hash.finalize().into())
}

fn node_key(original: &ActiveFileIntent, session: Uuid, height: u8, start: u64) -> Vec<u8> {
    [
        prefix(original).as_slice(),
        b"n",
        session.as_bytes(),
        &[height],
        &start.to_be_bytes(),
    ]
    .concat()
}

fn leaf(original: &ActiveFileIntent, head: &Head) -> Result<[u8; 32]> {
    if !matches!(head.phase, Phase::Published { .. }) {
        return Err(corrupt());
    }
    Ok(Sha256::new()
        .chain_update(b"tape-rs/paged-member-leaf/1")
        .chain_update(head.session.as_bytes())
        .chain_update(head.ordinal.to_be_bytes())
        .chain_update(head.seed)
        .chain_update(encode(&phase_key(original, head, b'p'), &head.phase)?)
        .finalize()
        .into())
}

fn parent_node(session: Uuid, height: u8, start: u64, left: [u8; 32], right: [u8; 32]) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"tape-rs/paged-member-node/1")
        .chain_update(session.as_bytes())
        .chain_update([height])
        .chain_update(start.to_be_bytes())
        .chain_update(left)
        .chain_update(right)
        .finalize()
        .into()
}

async fn append_member_rows(
    tr: &Transaction,
    original: &ActiveFileIntent,
    head: &mut Head,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    // head.phase already contains the prospective publication; its peaks
    // still represent exactly the predecessor count.
    let ordinal = head.ordinal;
    let count = ordinal.checked_add(1).ok_or_else(corrupt)?;
    let old_len = (u64::BITS - ordinal.leading_zeros()) as usize;
    if head.peaks.len() != old_len {
        return Err(corrupt());
    }
    let mut root = leaf(original, head)?;
    let mut start = ordinal;
    let mut rows = vec![(node_key(original, head.session, 0, start), root.to_vec())];
    let mut height = 0usize;
    while ordinal & (1u64 << height) != 0 {
        let left = *head.peaks.get(height).ok_or_else(corrupt)?;
        let width = 1u64 << height;
        let left_start = start.checked_sub(width).ok_or_else(corrupt)?;
        let key = node_key(original, head.session, height as u8, left_start);
        if left == [0; 32] || tr.get(&key, false).await?.as_deref() != Some(left.as_slice()) {
            return Err(corrupt());
        }
        start = left_start;
        head.peaks[height] = [0; 32];
        height += 1;
        root = parent_node(head.session, height as u8, start, left, root);
        rows.push((
            node_key(original, head.session, height as u8, start),
            root.to_vec(),
        ));
    }
    head.peaks
        .resize((u64::BITS - count.leading_zeros()) as usize, [0; 32]);
    head.peaks[height] = root;
    require_peaks(head)?;
    for (key, _) in &rows {
        if tr.get(key, false).await?.is_some() {
            return Err(corrupt());
        }
    }
    Ok(rows)
}

async fn require_membership_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
    latest: &Head,
    group: &Head,
) -> Result<()> {
    require_peaks(latest)?;
    let count = published_count(latest)?;
    if group.session != latest.session || group.ordinal >= count {
        return Err(corrupt());
    }
    let mut offset = 0u64;
    let mut peak_height = None;
    for (height, peak) in latest.peaks.iter().enumerate().rev() {
        if *peak == [0; 32] {
            continue;
        }
        let end = offset.checked_add(1u64 << height).ok_or_else(corrupt)?;
        if group.ordinal < end {
            peak_height = Some(height);
            break;
        }
        offset = end;
    }
    let peak_height = peak_height.ok_or_else(corrupt)?;
    let expected = latest.peaks[peak_height];
    let mut root = leaf(original, group)?;
    let leaf_key = node_key(original, group.session, 0, group.ordinal);
    if tr.get(&leaf_key, false).await?.as_deref() != Some(root.as_slice()) {
        return Err(corrupt());
    }
    let siblings = futures_util::future::try_join_all((0..peak_height).map(|height| async move {
        let width = 1u64 << height;
        let start = group.ordinal & !(width - 1);
        let key = node_key(original, group.session, height as u8, start ^ width);
        let raw = tr.get(&key, false).await?.ok_or_else(corrupt)?;
        let digest: [u8; 32] = raw.as_ref().try_into().map_err(|_| corrupt())?;
        if digest == [0; 32] {
            return Err(corrupt());
        }
        Ok::<_, CatalogError>(digest)
    }))
    .await?;
    for (height, sibling) in siblings.into_iter().enumerate() {
        let width = 1u64 << height;
        let start = group.ordinal & !(width - 1);
        let (left, right) = if start & width == 0 {
            (root, sibling)
        } else {
            (sibling, root)
        };
        root = parent_node(group.session, height as u8 + 1, start & !width, left, right);
    }
    if root != expected {
        return Err(corrupt());
    }
    Ok(())
}

pub(in crate::managed_catalog::reservation::body_admission) async fn has_head_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
) -> Result<bool> {
    Ok(load_head(tr, original).await?.is_some())
}

async fn load_head(tr: &Transaction, original: &ActiveFileIntent) -> Result<Option<Head>> {
    let key = head_key(original);
    let head = tr
        .get(&key, false)
        .await?
        .map(|raw| decode::<Head>(&key, &raw))
        .transpose()?;
    if let Some(head) = &head {
        require_peaks(head)?;
    }
    Ok(head)
}
fn point(head: &Head, position: usize, member: &Member) -> MemberPoint {
    MemberPoint {
        session: head.session,
        ordinal: head.ordinal,
        position: position as u16,
        seed: head.seed,
        admission: member.admission,
    }
}
async fn load_seed(
    tr: &Transaction,
    original: &ActiveFileIntent,
    head: &Head,
) -> Result<OriginalGroup> {
    let key = phase_key(original, head, b'r');
    let raw = tr.get(&key, false).await?.ok_or_else(corrupt)?;
    let seed: OriginalGroup = decode(&key, &raw)?;
    if digest(&raw) != head.seed
        || seed.session != head.session
        || seed.ordinal != head.ordinal
        || seed.members.is_empty()
        || seed.members.len() > MAX_PAGED_GROUP_FILES
        || seed.start >= seed.end
        || seed.bytes == 0
        || (seed.ordinal == 0) != (seed.predecessor == [0; 32])
        || (seed.ordinal == 0) != (seed.predecessor_source == [0; 32])
        || (seed.ordinal == 0) != (seed.prior_files == 0)
        || (seed.ordinal == 0) != (seed.prior_bytes == 0)
        || (seed.ordinal == 0 && seed.prior_shared)
        || seed
            .prior_files
            .checked_add(seed.members.len() as u64)
            .is_none()
        || seed.prior_bytes.checked_add(seed.bytes).is_none()
    {
        return Err(corrupt());
    }
    // Bounded members of this group; operation keys cannot alias another group.
    futures_util::future::try_join_all(seed.members.iter().enumerate().map(
        |(position, member)| async move {
            let key = point_key(original, member);
            if tr.get(&key, false).await?.as_deref()
                != Some(encode(&key, &point(head, position, member))?.as_slice())
            {
                return Err(corrupt());
            }
            Ok(())
        },
    ))
    .await?;
    Ok(seed)
}
async fn current(
    tr: &Transaction,
    admissions: &[&BodyAppendAdmission],
) -> Result<(Head, OriginalGroup)> {
    let first = admissions.first().ok_or_else(corrupt)?;
    let head = load_head(tr, &first.original).await?.ok_or_else(corrupt)?;
    let seed = load_seed(tr, &first.original, &head).await?;
    if seed
        != new_seed(
            admissions,
            head.session,
            head.ordinal,
            seed.predecessor,
            seed.predecessor_source,
            seed.prior_files,
            seed.prior_bytes,
            seed.prior_shared,
        )?
    {
        return Err(corrupt());
    }
    Ok((head, seed))
}

/// The current bounded writer has not yet qualified a second physical group.
/// Detect a terminal head before the old whole-volume admission scan. A
/// replay of the exact still-reserved original stays eligible for validation.
pub(in crate::managed_catalog) async fn require_first_reservation_at(
    tr: &Transaction,
    admissions: &[&BodyAppendAdmission],
) -> Result<()> {
    let first = admissions.first().ok_or_else(corrupt)?;
    if let Some(head) = load_head(tr, &first.original).await? {
        if matches!(head.phase, Phase::Published { .. }) {
            let predecessor = predecessor_at(
                tr,
                &first.original,
                first.route,
                first.original.owner_epoch,
                first.reservation,
            )
            .await?
            .ok_or_else(corrupt)?;
            if predecessor.end_block != first.start_block || predecessor.base != first.index {
                return Err(CatalogError::PoolBusy);
            }
            // Physical continuation and prefix retirement are not yet qualified.
            return Err(CatalogError::PoolBusy);
        }
        if head.phase != Phase::Reserved {
            return Err(CatalogError::PoolBusy);
        }
        require_reserved_at(tr, admissions).await?;
        require_sources_at(tr, admissions).await?;
    }
    Ok(())
}

pub(in crate::managed_catalog::reservation::body_admission) async fn require_reserved_at(
    tr: &Transaction,
    admissions: &[&BodyAppendAdmission],
) -> Result<()> {
    let (head, _) = current(tr, admissions).await?;
    let original = &admissions[0].original;
    if head.phase != Phase::Reserved
        || tr
            .get(&phase_key(original, &head, b'b'), false)
            .await?
            .is_some()
        || tr
            .get(&phase_key(original, &head, b'p'), false)
            .await?
            .is_some()
    {
        return Err(corrupt());
    }
    Ok(())
}

// Validate source identity at reservation and final registration boundaries.
// Segment-proof page writers use only the phase proof above.
async fn require_sources_at(tr: &Transaction, admissions: &[&BodyAppendAdmission]) -> Result<()> {
    futures_util::future::try_join_all(
        admissions
            .iter()
            .map(|admission| async move { saved_metadata_at(tr, admission, true).await }),
    )
    .await?;
    Ok(())
}

/// The first real paged reservation creates an immutable original descriptor.
/// Later physical continuation is deliberately not admitted by this tranche.
pub(in crate::managed_catalog) async fn reserve_first_at(
    tr: &Transaction,
    admissions: &[&BodyAppendAdmission],
) -> Result<()> {
    let first = admissions.first().ok_or_else(corrupt)?;
    let original = &first.original;
    if let Some(head) = load_head(tr, original).await? {
        if head.phase != Phase::Reserved {
            return Err(CatalogError::PoolBusy);
        }
        require_reserved_at(tr, admissions).await?;
        require_sources_at(tr, admissions).await?;
        return Ok(());
    }
    let seed = new_seed(admissions, first.batch, 0, [0; 32], [0; 32], 0, 0, false)?;
    install_seed(tr, original, seed, Vec::new(), admissions).await
}

async fn install_seed(
    tr: &Transaction,
    original: &ActiveFileIntent,
    seed: OriginalGroup,
    peaks: Vec<[u8; 32]>,
    admissions: &[&BodyAppendAdmission],
) -> Result<()> {
    // Counter or capacity overflow is a real admission boundary. It must be
    // rejected before committing any original Q or issuing body WRITE.
    seed.totals()?;
    seed.ordinal.checked_add(1).ok_or_else(corrupt)?;
    let mut head = Head {
        session: seed.session,
        ordinal: seed.ordinal,
        seed: [0; 32],
        phase: Phase::Reserved,
        peaks,
    };
    let seed_key = phase_key(original, &head, b'r');
    let seed_value = encode(&seed_key, &seed)?;
    head.seed = digest(&seed_value);
    let mut rows = vec![(seed_key, seed_value)];
    for (position, member) in seed.members.iter().enumerate() {
        let key = point_key(original, member);
        rows.push((key.clone(), encode(&key, &point(&head, position, member))?));
    }
    let metadata =
        futures_util::future::try_join_all(admissions.iter().map(|admission| async move {
            Ok::<_, CatalogError>((
                metadata_key(admission),
                captured_metadata_at(tr, admission).await?,
            ))
        }))
        .await?;
    rows.extend(metadata);
    for (key, _) in &rows {
        if tr.get(key, false).await?.is_some() {
            return Err(corrupt());
        }
    }
    for tag in [b'b', b'p'] {
        if tr
            .get(&phase_key(original, &head, tag), false)
            .await?
            .is_some()
        {
            return Err(corrupt());
        }
    }
    let key = head_key(original);
    let value = encode(&key, &head)?;
    for (key, value) in rows {
        tr.set(&key, &value);
    }
    tr.set(&key, &value);
    Ok(())
}
fn metadata_key(admission: &BodyAppendAdmission) -> Vec<u8> {
    let original = &admission.original;
    [
        prefix(original).as_slice(),
        b"x",
        &original.request_epoch.to_be_bytes(),
        original.operation_id.as_bytes(),
    ]
    .concat()
}

/// The source digest is part of the original admission. Save the exact
/// canonical source alongside Q; no later caller may substitute attributes.
async fn captured_metadata_at(
    tr: &Transaction,
    admission: &BodyAppendAdmission,
) -> Result<Vec<u8>> {
    let page = s3_upload::shared_metadata_page_at(tr, &admission.original.request()).await?;
    if digest(&page) != admission.paged_metadata {
        return Err(CatalogError::Invalid("分页原上传属性已改变"));
    }
    Ok(page)
}

async fn saved_metadata_at(
    tr: &Transaction,
    admission: &BodyAppendAdmission,
    current: bool,
) -> Result<Option<crate::ltfs::volume::FileMetadata>> {
    let key = metadata_key(admission);
    let page = tr.get(&key, false).await?.ok_or_else(corrupt)?;
    if digest(&page) != admission.paged_metadata {
        return Err(corrupt());
    }
    if current && captured_metadata_at(tr, admission).await? != page.as_ref() {
        return Err(corrupt());
    }
    s3_upload::decode_shared_metadata_page(&page, &admission.original.request())
}

pub(in crate::managed_catalog::reservation::body_admission::durable) async fn require_metadata_at(
    tr: &Transaction,
    members: &[(&DurableBodyEvidence, &IndexDebt)],
    current: bool,
) -> Result<()> {
    futures_util::future::try_join_all(members.iter().map(|(proof, debt)| async move {
        use crate::ltfs::index::{XATTR_MD5, XATTR_SHA256};
        let source = saved_metadata_at(tr, &proof.admission, current).await?;
        let actual = &debt.file;
        if let Some(source) = &source {
            let expected = crate::ltfs::index::NodeMeta {
                file_uid: actual.meta.file_uid,
                ..source.meta.clone()
            };
            if actual.meta != expected {
                return Err(corrupt());
            }
        } else if actual.meta.readonly {
            return Err(corrupt());
        }
        let content_attr =
            |attr: &&crate::ltfs::index::Xattr| attr.key != XATTR_MD5 && attr.key != XATTR_SHA256;
        if !actual.xattrs.iter().filter(content_attr).eq(source
            .iter()
            .flat_map(|metadata| metadata.xattrs.iter())
            .filter(content_attr))
        {
            return Err(CatalogError::Corrupt("分页原写入文件属性与预约不同"));
        }
        Ok::<_, CatalogError>(())
    }))
    .await?;
    Ok(())
}

fn body_value(key: &[u8], group: &Group) -> Vec<u8> {
    let mut raw = Vec::with_capacity(GROUP_BYTES);
    group.encode(&mut raw);
    seal(key, &raw)
}

/// The last fallible preparation in the original registration transaction.
/// No directory visibility is changed and no original reservation is released.
pub(in crate::managed_catalog::reservation::body_admission) async fn register_at(
    tr: &Transaction,
    members: &[(&DurableBodyEvidence, &IndexDebt)],
) -> Result<()> {
    require_metadata_at(tr, members, true).await?;
    let admissions = members
        .iter()
        .map(|(proof, _)| &proof.admission)
        .collect::<Vec<_>>();
    let original = &admissions[0].original;
    let (mut head, seed) = current(tr, &admissions).await?;
    let group = Group::capture(members)?;
    if head.ordinal != 0 {
        let prior = group_head_at(tr, original, &head, head.ordinal - 1).await?;
        let key = phase_key(original, &prior, b'b');
        let raw = tr.get(&key, false).await?.ok_or_else(corrupt)?;
        let Phase::Published {
            body,
            prefix,
            source,
            ..
        } = prior.phase
        else {
            return Err(corrupt());
        };
        if digest(&raw) != body
            || raw.len() != GROUP_BYTES + 32
            || seal(&key, &raw[32..]).as_slice() != raw.as_ref()
            || prefix != seed.predecessor
            || source != seed.predecessor_source
        {
            return Err(corrupt());
        }
        require_paged_chain(&[decode_group(&raw[32..])?, group.clone()])?;
    }
    if group.scope != seed.scope
        || group.batch != seed.batch
        || group.start != seed.start
        || group.end != seed.end
        || group.bytes != seed.bytes
        || group.files != seed.members.len()
    {
        return Err(corrupt());
    }
    let key = phase_key(original, &head, b'b');
    let value = body_value(&key, &group);
    let body = digest(&value);
    if head.phase == (Phase::Registered { body }) {
        if tr.get(&key, false).await?.as_deref() != Some(value.as_slice())
            || tr
                .get(&phase_key(original, &head, b'p'), false)
                .await?
                .is_some()
        {
            return Err(corrupt());
        }
        return Ok(());
    }
    if head.phase != Phase::Reserved
        || tr.get(&key, false).await?.is_some()
        || tr
            .get(&phase_key(original, &head, b'p'), false)
            .await?
            .is_some()
    {
        return Err(corrupt());
    }
    head.phase = Phase::Registered { body };
    let hkey = head_key(original);
    let hvalue = encode(&hkey, &head)?;
    tr.set(&key, &value);
    tr.set(&hkey, &hvalue);
    Ok(())
}
async fn require_body(
    tr: &Transaction,
    original: &ActiveFileIntent,
    head: &Head,
    members: &[(&DurableBodyEvidence, &IndexDebt)],
) -> Result<[u8; 32]> {
    let key = phase_key(original, head, b'b');
    let value = body_value(&key, &Group::capture(members)?);
    if tr.get(&key, false).await?.as_deref() != Some(value.as_slice()) {
        return Err(corrupt());
    }
    Ok(digest(&value))
}
fn published_phase(
    seed: &OriginalGroup,
    head: &Head,
    body: [u8; 32],
    group_source: [u8; 32],
    marker: &[u8],
) -> Phase {
    let marker = digest(marker);
    Phase::Published {
        body,
        marker,
        prefix: published_prefix(seed, head, body, marker),
        source: cumulative_source(seed, group_source),
    }
}

fn published_prefix(
    seed: &OriginalGroup,
    head: &Head,
    body: [u8; 32],
    marker: [u8; 32],
) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"tape-rs/paged-append-prefix/1")
        .chain_update(seed.predecessor)
        .chain_update(head.seed)
        .chain_update(body)
        .chain_update(marker)
        .finalize()
        .into()
}

fn cumulative_source(seed: &OriginalGroup, group_source: [u8; 32]) -> [u8; 32] {
    if seed.ordinal == 0 {
        group_source
    } else {
        Sha256::new()
            .chain_update(b"tape-rs/deferred-common-checkpoint/1")
            .chain_update(seed.predecessor_source)
            .chain_update(group_source)
            .finalize()
            .into()
    }
}

/// All fallible work precedes the caller's last local execution check. The
/// returned writes are applied in the exact typed marker transaction.
pub(in crate::managed_catalog::reservation::body_admission) async fn prepare_publication_at(
    tr: &Transaction,
    members: &[(&DurableBodyEvidence, &IndexDebt)],
    marker: &[u8],
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    require_metadata_at(tr, members, true).await?;
    let admissions = members
        .iter()
        .map(|(proof, _)| &proof.admission)
        .collect::<Vec<_>>();
    let original = &admissions[0].original;
    let (mut head, seed) = current(tr, &admissions).await?;
    let body = require_body(tr, original, &head, members).await?;
    let key = phase_key(original, &head, b'p');
    if head.phase != (Phase::Registered { body }) || tr.get(&key, false).await?.is_some() {
        return Err(corrupt());
    }
    head.phase = published_phase(&seed, &head, body, ordered_source_proof(members)?, marker);
    let value = encode(&key, &head.phase)?;
    let mut rows = append_member_rows(tr, original, &mut head).await?;
    let hkey = head_key(original);
    let hvalue = encode(&hkey, &head)?;
    rows.extend([(key, value), (hkey, hvalue)]);
    Ok(rows)
}
pub(in crate::managed_catalog::reservation::body_admission) async fn require_registered_at(
    tr: &Transaction,
    members: &[(&DurableBodyEvidence, &IndexDebt)],
) -> Result<()> {
    require_metadata_at(tr, members, true).await?;
    let admissions = members
        .iter()
        .map(|(proof, _)| &proof.admission)
        .collect::<Vec<_>>();
    let leader = &admissions[0].original;
    let (head, _) = current(tr, &admissions).await?;
    let body = require_body(tr, leader, &head, members).await?;
    if head.phase != (Phase::Registered { body })
        || tr
            .get(&phase_key(leader, &head, b'p'), false)
            .await?
            .is_some()
    {
        return Err(corrupt());
    }
    Ok(())
}

async fn require_publication(
    tr: &Transaction,
    original: &ActiveFileIntent,
    head: &Head,
    seed: &OriginalGroup,
    members: &[(&DurableBodyEvidence, &IndexDebt)],
    marker: &[u8],
) -> Result<()> {
    require_metadata_at(tr, members, false).await?;
    let body = require_body(tr, original, head, members).await?;
    let phase = published_phase(seed, head, body, ordered_source_proof(members)?, marker);
    let key = phase_key(original, head, b'p');
    if head.phase != phase
        || tr.get(&key, false).await?.as_deref() != Some(encode(&key, &phase)?.as_slice())
    {
        return Err(corrupt());
    }
    Ok(())
}

pub(crate) struct PagedAppendPredecessor {
    pub files: u64,
    pub bytes: u64,
    pub end_block: u64,
    pub base: ActiveIndexIdentity,
    pub source_proof: [u8; 32],
    pub after_view: [u8; 32],
    pub after_uid: u64,
    pub prefix: [u8; 32],
}

impl ManagedCatalog {
    /// Metadata-only predecessor eligibility for a later original. A caller
    /// must still establish physical continuation before a reservation/WRITE.
    pub(crate) async fn paged_append_predecessor(
        &self,
        next: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<Option<PagedAppendPredecessor>> {
        let tr = self.db.create_trx()?;
        predecessor_at(&tr, next, route, epoch, reservation).await
    }
}

async fn predecessor_at(
    tr: &Transaction,
    next: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: crate::scsi::reservation::ReservationKey,
) -> Result<Option<PagedAppendPredecessor>> {
    let Some(head) = load_head(tr, next).await? else {
        return Ok(None);
    };
    let proof = published_append_head_at(tr, next, &head, route, epoch, reservation).await?;
    let next_member = Member {
        epoch: next.request_epoch,
        operation: next.operation_id,
        admission: [0; 32],
    };
    if tr
        .get(&point_key(next, &next_member), false)
        .await?
        .is_some()
        || tr.get(&record_key(next), false).await?.is_some()
        || claim_conflicts(tr, &receipt_stub(next)).await?
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(Some(PagedAppendPredecessor {
        files: proof.files,
        bytes: proof.bytes,
        end_block: proof.end,
        base: proof.base,
        source_proof: proof.source_proof,
        after_view: proof.after,
        after_uid: proof.after_uid,
        prefix: proof.prefix,
    }))
}

async fn read_admission(
    tr: &Transaction,
    original: &ActiveFileIntent,
    member: &Member,
) -> Result<BodyAppendAdmission> {
    let mut key = volume_prefix(original);
    key.extend_from_slice(&member.epoch.to_be_bytes());
    key.extend_from_slice(member.operation.as_bytes());
    let raw = tr.get(&key, false).await?.ok_or_else(corrupt)?;
    if digest(&raw) != member.admission {
        return Err(corrupt());
    }
    BodyAppendAdmission::decode(&raw, original.namespace, member.epoch, member.operation)
}

/// Metadata proof common to route selection and final append admission.
async fn published_append_head_at(
    tr: &Transaction,
    next: &ActiveFileIntent,
    head: &Head,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: crate::scsi::reservation::ReservationKey,
) -> Result<PagedPrefixProof> {
    let namespace = volume_write_binding::require_deferred_checkpoint_writer_at(
        tr,
        &next.library_serial,
        route,
        epoch,
        next.volume_id,
        reservation,
    )
    .await?;
    if namespace != next.namespace || next.owner_epoch != epoch {
        return Err(CatalogError::OwnerFenced);
    }
    if !matches!(head.phase, Phase::Published { .. }) {
        return Err(CatalogError::PoolBusy);
    }
    let proof = snapshot_with_head(tr, next, head).await?;
    let seed = load_seed(tr, next, head).await?;
    let (leader, group_route, group_reservation) = if seed.shared {
        let pending = super::super::super::super::shared_records::load_paged_shared_at(
            tr, next, seed.batch, false,
        )
        .await?;
        (
            pending.plan().members()[0].intent().clone(),
            pending.plan().route,
            pending.plan().reservation(),
        )
    } else {
        let admission = read_admission(tr, next, &seed.members[0]).await?;
        (admission.original, admission.route, admission.reservation)
    };
    if leader.owner_epoch != epoch
        || group_route != route
        || group_reservation != reservation
        || leader.volume_scan_id != next.volume_scan_id
        || leader.volume_generation != next.volume_generation
        || leader.pool_id != next.pool_id
        || leader.library_serial != next.library_serial
    {
        return Err(CatalogError::OwnerFenced);
    }
    checkpoint::require_no_unregistered_checkpoint_at(tr, &proof.first_leader).await?;
    volume_write_binding::require_execution_at(tr, namespace, next.volume_id, epoch).await?;
    ManagedCatalog::verify_reserved_append_tail_at(
        tr,
        &leader.library_serial,
        route,
        epoch,
        proof.base,
        proof.start,
    )
    .await?;
    // Only the current final original is re-proved at append admission.
    // Older original membership is retained by the immutable tree root.
    any_group_with_head(tr, next, head, head.ordinal, false).await?;
    Ok(proof)
}

/// Advisory qualification from the actor's exact retained physical session.
/// The current writer binding supplies claim and epoch; the immutable first
/// original addresses the head without scanning the growing prefix.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::managed_catalog) struct QualifiedPagedRoute {
    request_epoch: u64,
    operation: Uuid,
    membership_root: [u8; 32],
    prefix: [u8; 32],
    source: [u8; 32],
    end: u64,
    groups: u64,
    pub(in crate::managed_catalog) shared: bool,
}

pub(in crate::managed_catalog) async fn qualify_route_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: crate::scsi::reservation::ReservationKey,
    witness: &crate::ltfs::volume::PagedRouteWitness,
    shared: bool,
) -> Result<QualifiedPagedRoute> {
    let head = load_head(tr, original)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let proof = published_append_head_at(tr, original, &head, route, epoch, reservation).await?;
    if proof.base != witness.base
        || proof.source_proof != witness.source
        || proof.after != witness.after
        || proof.end != witness.end
        || proof.group_count != witness.groups
        || (proof.has_shared && !shared)
    {
        return Err(CatalogError::Incomplete);
    }
    Ok(QualifiedPagedRoute {
        request_epoch: proof.first_leader.request_epoch,
        operation: proof.first_leader.operation_id,
        membership_root: proof.membership_root,
        prefix: proof.prefix,
        source: proof.source_proof,
        end: proof.end,
        groups: proof.group_count,
        shared,
    })
}

pub(in crate::managed_catalog) async fn qualified_route_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    epoch: u64,
    base: ActiveIndexIdentity,
    reservation: crate::scsi::reservation::ReservationKey,
    qualified: &QualifiedPagedRoute,
) -> Result<bool> {
    let namespace = route.route.namespace;
    let mut key = volume_prefix_for(namespace, base.volume_uuid);
    key.extend_from_slice(&qualified.request_epoch.to_be_bytes());
    key.extend_from_slice(qualified.operation.as_bytes());
    let original = if let Some(raw) = tr.get(&key, false).await? {
        let admission = BodyAppendAdmission::decode(
            &raw,
            namespace,
            qualified.request_epoch,
            qualified.operation,
        )?;
        if !admission.paged_visibility
            || admission.index != base
            || admission.reservation != reservation
            || admission.route != route
        {
            return Ok(false);
        }
        admission.original
    } else if qualified.shared {
        match super::super::super::super::shared_records::load_original_member_identity_at(
            tr,
            namespace,
            base.volume_uuid,
            qualified.request_epoch,
            qualified.operation,
        )
        .await
        {
            Ok(original) => original,
            Err(CatalogError::Incomplete) => return Ok(false),
            Err(error) => return Err(error),
        }
    } else {
        return Ok(false);
    };
    let original = &original;
    if original.library_serial != serial || original.owner_epoch != epoch {
        return Ok(false);
    }
    let Some(head) = load_head(tr, original).await? else {
        return Ok(false);
    };
    if !matches!(head.phase, Phase::Published { .. }) {
        return Ok(false);
    }
    let proof = published_append_head_at(tr, original, &head, route, epoch, reservation).await?;
    Ok(proof.first_leader == *original
        && proof.base == base
        && proof.membership_root == qualified.membership_root
        && proof.prefix == qualified.prefix
        && proof.source_proof == qualified.source
        && proof.end == qualified.end
        && proof.group_count == qualified.groups
        && (!proof.has_shared || qualified.shared))
}

/// Advisory destination while one exact original owns the paged lane.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::managed_catalog) struct OpenPagedRoute {
    request_epoch: u64,
    operation: Uuid,
    session: Uuid,
    ordinal: u64,
    seed: [u8; 32],
    batch: Uuid,
    shared_group: bool,
    pub(in crate::managed_catalog) shared: bool,
}

pub(in crate::managed_catalog) async fn qualify_admitted_queue_at(
    tr: &Transaction,
    admission: &BodyAppendAdmission,
    shared: bool,
) -> Result<()> {
    volume_write_binding::qualify_open_paged_route_at(
        tr,
        admission.route,
        &admission.original,
        admission.reservation,
        shared,
    )
    .await
}

pub(in crate::managed_catalog) async fn qualify_open_route_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    reservation: crate::scsi::reservation::ReservationKey,
    shared: bool,
) -> Result<OpenPagedRoute> {
    let head = load_head(tr, original).await?.ok_or_else(corrupt)?;
    if head.phase != Phase::Reserved {
        return Err(CatalogError::Incomplete);
    }
    let seed = load_seed(tr, original, &head).await?;
    let hint = OpenPagedRoute {
        request_epoch: original.request_epoch,
        operation: original.operation_id,
        session: head.session,
        ordinal: head.ordinal,
        seed: head.seed,
        batch: seed.batch,
        shared_group: seed.shared,
        shared,
    };
    let (_, base) =
        active_volume::observed_at(tr, &original.library_serial, original.volume_id).await?;
    if !open_route_at(
        tr,
        &original.library_serial,
        route,
        original.owner_epoch,
        base,
        reservation,
        &hint,
    )
    .await?
    {
        return Err(CatalogError::Incomplete);
    }
    Ok(hint)
}

pub(in crate::managed_catalog) async fn open_route_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    epoch: u64,
    base: ActiveIndexIdentity,
    reservation: crate::scsi::reservation::ReservationKey,
    hint: &OpenPagedRoute,
) -> Result<bool> {
    use super::super::super::super::shared_records::DeferredSharedReservation;
    let namespace = route.route.namespace;
    if active_volume::recovery_active(tr, base.volume_uuid).await? {
        return Ok(false);
    }
    let mut key = volume_prefix_for(namespace, base.volume_uuid);
    let (original, bound_scope, member_digest) = if hint.shared_group {
        key.extend_from_slice(hint.batch.as_bytes());
        let Some(raw) = tr.get(&key, false).await? else {
            return Ok(false);
        };
        let pending = DeferredSharedReservation::decode(&raw)?;
        let plan = pending.plan();
        let original = plan.members()[0].intent().clone();
        if !hint.shared
            || plan.index() != base
            || plan.reservation() != reservation
            || plan.route != route
        {
            return Ok(false);
        }
        let scope = scope_for_parts(
            &original,
            plan.route,
            plan.index(),
            plan.partition(),
            crate::tape::commands::BATCH_RECORD_BYTES as u32,
            plan.reservation(),
        );
        (original, scope, pending.fingerprint())
    } else {
        key.extend_from_slice(&hint.request_epoch.to_be_bytes());
        key.extend_from_slice(hint.operation.as_bytes());
        let Some(raw) = tr.get(&key, false).await? else {
            return Ok(false);
        };
        let admission =
            BodyAppendAdmission::decode(&raw, namespace, hint.request_epoch, hint.operation)?;
        if !admission.paged_visibility
            || admission.index != base
            || admission.route != route
            || admission.reservation != reservation
        {
            return Ok(false);
        }
        let scope = scope_for(&admission);
        (admission.original, scope, digest(&raw))
    };
    if original.library_serial != serial
        || original.owner_epoch != epoch
        || original.volume_id != base.volume_uuid
        || original.namespace != namespace
        || original.request_epoch != hint.request_epoch
        || original.operation_id != hint.operation
    {
        return Ok(false);
    }
    let Some(head) = load_head(tr, &original).await? else {
        return Ok(false);
    };
    if head.session != hint.session || head.ordinal != hint.ordinal || head.seed != hint.seed {
        return Ok(false);
    }
    let seed = load_seed(tr, &original, &head).await?;
    if seed.scope != bound_scope
        || seed.batch != hint.batch
        || seed.shared != hint.shared_group
        || seed.members.first().is_none_or(|member| {
            member.epoch != hint.request_epoch
                || member.operation != hint.operation
                || member.admission != member_digest
        })
        || (seed.prior_shared && !hint.shared)
    {
        return Ok(false);
    }
    let root = if head.ordinal == 0 {
        original.clone()
    } else {
        let root_head = group_head_at(tr, &original, &head, 0).await?;
        let root_seed = load_seed(tr, &original, &root_head).await?;
        if root_seed.shared {
            super::super::super::super::shared_records::load_paged_shared_at(
                tr,
                &original,
                root_seed.batch,
                false,
            )
            .await?
            .plan()
            .members()[0]
                .intent()
                .clone()
        } else {
            read_admission(tr, &original, &root_seed.members[0])
                .await?
                .original
        }
    };
    checkpoint::require_no_unregistered_checkpoint_at(tr, &root).await?;
    if root != original {
        checkpoint::require_no_unregistered_checkpoint_at(tr, &original).await?;
    }
    volume_write_binding::require_execution_at(tr, namespace, original.volume_id, epoch).await?;
    Ok(true)
}

#[cfg(test)]
impl QualifiedPagedRoute {
    pub(in crate::managed_catalog) fn fixture_stale_root(&mut self) {
        self.membership_root[0] ^= 1;
    }
}

#[cfg(test)]
impl ManagedCatalog {
    pub(crate) async fn fixture_qualified_route_issued_checkpoint(
        &self,
        original: &ActiveFileIntent,
        owner: &DriveReadOwner,
        route: ActiveLibraryRoute,
        pool: &PoolRecord,
    ) {
        let tr = self.db.create_trx().unwrap();
        let head = load_head(&tr, original).await.unwrap().unwrap();
        let proof = snapshot_with_head(&tr, original, &head).await.unwrap();
        let issue = checkpoint::fixture_typed_issue_key(&proof.first_leader);
        assert!(tr.get(&issue, false).await.unwrap().is_none());
        // Any already issued (including damaged) evidence must exclude
        // routing before a body is consumed, independent of actor readiness.
        tr.set(&issue, b"issued checkpoint fixture");
        tr.commit().await.unwrap();
        assert!(
            self.loaded_write_candidate(&original.library_serial, route, &owner.drive, pool)
                .await
                .unwrap()
                .is_none()
        );
        let tr = self.db.create_trx().unwrap();
        tr.clear(&issue);
        tr.commit().await.unwrap();
    }
    pub(crate) async fn fixture_paged_old_membership_damage(
        &self,
        first: &ActiveFileIntent,
        route: ActiveLibraryRoute,
    ) {
        let tr = self.db.create_trx().unwrap();
        let head = load_head(&tr, first).await.unwrap().unwrap();
        assert!(published_count(&head).unwrap() >= 4);
        // The first original now has a membership path through a subtree of
        // two later groups. Changing this edge must fail its original receipt.
        let key = node_key(first, head.session, 1, 2);
        let raw = tr.get(&key, false).await.unwrap().unwrap().to_vec();
        tr.set(&key, &[0x7a; 32]);
        tr.commit().await.unwrap();
        assert!(
            self.active_upload_result(&first.request(), route)
                .await
                .is_err()
        );
        let tr = self.db.create_trx().unwrap();
        tr.set(&key, &raw);
        tr.commit().await.unwrap();
        assert_eq!(
            self.active_upload_result(&first.request(), route)
                .await
                .unwrap(),
            Some(PublishOutcome::AlreadyApplied(1))
        );
    }

    pub(in crate::managed_catalog) async fn fixture_paged_reserved_orphan_refuses_replay(
        &self,
        admissions: &[BodyAppendAdmission],
    ) {
        let original = &admissions[0].original;
        for tag in [b'b', b'p'] {
            let tr = self.db.create_trx().unwrap();
            let head = load_head(&tr, original).await.unwrap().unwrap();
            let key = phase_key(original, &head, tag);
            assert!(tr.get(&key, false).await.unwrap().is_none());
            let head_raw = tr
                .get(&head_key(original), false)
                .await
                .unwrap()
                .unwrap()
                .to_vec();
            tr.set(&key, b"orphan-phase");
            tr.commit().await.unwrap();
            assert!(matches!(
                self.reserve_active_deferred_group(admissions).await,
                Err(CatalogError::Corrupt(_))
            ));
            let tr = self.db.create_trx().unwrap();
            assert_eq!(
                tr.get(&head_key(original), false)
                    .await
                    .unwrap()
                    .unwrap()
                    .as_ref(),
                head_raw.as_slice()
            );
            assert_eq!(
                tr.get(&key, false).await.unwrap().unwrap().as_ref(),
                b"orphan-phase"
            );
            let refs = admissions.iter().collect::<Vec<_>>();
            super::super::super::super::require_exact_group_at(&tr, &refs)
                .await
                .unwrap();
            tr.clear(&key);
            tr.commit().await.unwrap();
        }
        self.reserve_active_deferred_group(admissions)
            .await
            .unwrap();
    }

    pub(crate) async fn fixture_paged_predecessor_bad_point(
        &self,
        next: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
    ) {
        let tr = self.db.create_trx().unwrap();
        let head = load_head(&tr, next).await.unwrap().unwrap();
        let seed = load_seed(&tr, next, &head).await.unwrap();
        let key = point_key(next, seed.members.last().unwrap());
        let original = tr.get(&key, false).await.unwrap().unwrap().to_vec();
        tr.clear(&key);
        tr.commit().await.unwrap();
        assert!(matches!(
            self.paged_append_predecessor(next, route, epoch, reservation)
                .await,
            Err(CatalogError::Corrupt(_))
        ));
        let tr = self.db.create_trx().unwrap();
        tr.set(&key, &original);
        tr.commit().await.unwrap();
        assert!(
            self.paged_append_predecessor(next, route, epoch + 1, reservation)
                .await
                .is_err()
        );
        assert!(
            self.paged_append_predecessor(next, route, epoch, reservation)
                .await
                .unwrap()
                .is_some()
        );
    }
}

/// Exact prefix identity; marker root authenticates publication while source
/// proof matches the physical continuation hash in the local volume session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::managed_catalog::reservation::body_admission) struct PagedPrefixProof {
    pub session: Uuid,
    pub has_shared: bool,
    pub membership_root: [u8; 32],
    pub start: u64,
    pub scope: [u8; 32],
    pub first_leader: ActiveFileIntent,
    pub group_count: u64,
    pub files: u64,
    pub bytes: u64,
    pub source_proof: [u8; 32],
    pub prefix: [u8; 32],
    pub base: ActiveIndexIdentity,
    pub end: u64,
    pub after: [u8; 32],
    pub after_uid: u64,
}
fn member_for(original: &ActiveFileIntent) -> Member {
    Member {
        epoch: original.request_epoch,
        operation: original.operation_id,
        admission: [0; 32],
    }
}
async fn load_point(tr: &Transaction, original: &ActiveFileIntent) -> Result<Option<MemberPoint>> {
    let key = point_key(original, &member_for(original));
    tr.get(&key, false)
        .await?
        .map(|raw| decode(&key, &raw))
        .transpose()
}
fn archive_key(original: &ActiveFileIntent, session: Uuid) -> Vec<u8> {
    [prefix(original).as_slice(), b"a", session.as_bytes()].concat()
}
async fn group_head_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
    latest: &Head,
    ordinal: u64,
) -> Result<Head> {
    if ordinal > latest.ordinal {
        return Err(corrupt());
    }
    if ordinal == latest.ordinal {
        return Ok(latest.clone());
    }
    let mut head = Head {
        session: latest.session,
        ordinal,
        seed: [0; 32],
        phase: Phase::Reserved,
        peaks: Vec::new(),
    };
    let key = phase_key(original, &head, b'r');
    let raw = tr.get(&key, false).await?.ok_or_else(corrupt)?;
    head.seed = digest(&raw);
    let key = phase_key(original, &head, b'p');
    head.phase = decode(&key, &tr.get(&key, false).await?.ok_or_else(corrupt)?)?;
    if !matches!(head.phase, Phase::Published { .. }) {
        return Err(corrupt());
    }
    require_membership_at(tr, original, latest, &head).await?;
    Ok(head)
}
async fn historical_admission(
    tr: &Transaction,
    original: &ActiveFileIntent,
    member: &Member,
) -> Result<BodyAppendAdmission> {
    let key = record_key_for_identity(
        original.namespace,
        original.volume_id,
        member.epoch,
        member.operation,
        super::super::super::SUBTYPE,
    );
    let raw = tr.get(&key, false).await?.ok_or_else(corrupt)?;
    let proof = DurableBodyEvidence::decode_for_key(
        original.namespace,
        original.volume_id,
        member.epoch,
        member.operation,
        &raw,
    )?;
    if digest(&proof.admission.encode()) != member.admission {
        return Err(corrupt());
    }
    Ok(proof.admission)
}
async fn published_seed_leader(
    tr: &Transaction,
    original: &ActiveFileIntent,
    head: &Head,
    seed: &OriginalGroup,
) -> Result<(ActiveFileIntent, ActiveIndexIdentity)> {
    let member = &seed.members[0];
    if seed.shared {
        let pending = super::super::super::super::shared_records::load_original_identity_at(
            tr,
            original.namespace,
            original.volume_id,
            seed.batch,
        )
        .await?;
        require_shared_seed(seed, head, &pending)?;
        return Ok((
            pending.plan().members()[0].intent().clone(),
            pending.plan().index(),
        ));
    }
    let admission = historical_admission(tr, original, member).await?;
    if seed.scope != scope_for(&admission) || seed.batch != admission.batch {
        return Err(corrupt());
    }
    Ok((admission.original, admission.index))
}
async fn require_claims_at(tr: &Transaction, member: &ActiveFileIntent) -> Result<()> {
    let receipt = receipt_stub(member);
    let reverse = super::super::super::super::super::volume_key(member);
    let upgraded = super::super::super::super::super::upgraded_key(member);
    let (claims, saved, reverse, upgraded) = futures_util::try_join!(
        claims_match(tr, member),
        matching_at(tr, &receipt),
        async { Ok::<_, CatalogError>(tr.get(&reverse, false).await?) },
        async { Ok::<_, CatalogError>(tr.get(&upgraded, false).await?) }
    )?;
    if !claims
        || saved.is_none_or(|(saved, _)| saved != *member)
        || reverse.as_deref() != Some(member.namespace.as_bytes())
        || upgraded.is_some()
    {
        return Err(corrupt());
    }
    Ok(())
}

/// Current original group proof independent of whole-volume range scans.
pub(in crate::managed_catalog::reservation::body_admission) async fn live_group_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
) -> Result<Vec<BodyAppendAdmission>> {
    let (point, latest) =
        futures_util::try_join!(load_point(tr, original), load_head(tr, original))?;
    let point = point.ok_or_else(corrupt)?;
    let latest = latest.ok_or_else(corrupt)?;
    if point.session != latest.session {
        return Err(corrupt());
    }
    let head = group_head_at(tr, original, &latest, point.ordinal).await?;
    let seed = load_seed(tr, original, &head).await?;
    if point.seed != head.seed
        || seed
            .members
            .get(point.position as usize)
            .is_none_or(|member| {
                member.epoch != original.request_epoch
                    || member.operation != original.operation_id
                    || member.admission != point.admission
            })
    {
        return Err(corrupt());
    }
    // group_head_at authenticates older ordinals through the sealed peaks.
    // Current WRITE authority stays group-local and never loads that path.
    let members =
        futures_util::future::try_join_all(seed.members.iter().map(|member| async move {
            let admission = read_admission(tr, original, member).await?;
            require_claims_at(tr, &admission.original).await?;
            Ok::<_, CatalogError>(admission)
        }))
        .await?;
    let refs = members.iter().collect::<Vec<_>>();
    if seed
        != new_seed(
            &refs,
            head.session,
            head.ordinal,
            seed.predecessor,
            seed.predecessor_source,
            seed.prior_files,
            seed.prior_bytes,
            seed.prior_shared,
        )?
    {
        return Err(corrupt());
    }
    Ok(members)
}

/// Authenticate the first original and the exact final published phase.
/// This is bounded regardless of the number of groups in the session.
async fn snapshot_with_head(
    tr: &Transaction,
    original: &ActiveFileIntent,
    latest: &Head,
) -> Result<PagedPrefixProof> {
    let Phase::Published { prefix, source, .. } = latest.phase else {
        return Err(CatalogError::PoolBusy);
    };
    require_membership_at(tr, original, latest, latest).await?;
    let first = group_head_at(tr, original, latest, 0).await?;
    let (first_seed, last_seed) = futures_util::try_join!(
        load_seed(tr, original, &first),
        load_seed(tr, original, latest)
    )?;
    let (first_leader, first_base) =
        published_seed_leader(tr, original, &first, &first_seed).await?;
    let last = archived_group_phase_at(tr, original, latest, &last_seed).await?;
    if first.ordinal != latest.ordinal {
        let first_group = archived_group_phase_at(tr, original, &first, &first_seed).await?;
        require_paged_chain(&[first_group])?;
    }
    require_paged_chain(std::slice::from_ref(&last))?;
    let (files, bytes) = last_seed.totals()?;
    if first_seed.scope != last_seed.scope
        || first_seed.prior_files != 0
        || first_seed.prior_bytes != 0
    {
        return Err(corrupt());
    }
    Ok(PagedPrefixProof {
        session: latest.session,
        has_shared: last_seed.shared || last_seed.prior_shared,
        membership_root: membership_root(latest)?,
        start: first_seed.start,
        scope: first_seed.scope,
        first_leader,
        group_count: published_count(latest)?,
        files,
        bytes,
        source_proof: source,
        prefix,
        base: first_base,
        end: last.end,
        after: last.after,
        after_uid: last.after_uid,
    })
}

async fn group_with_head(
    tr: &Transaction,
    original: &ActiveFileIntent,
    latest: &Head,
    ordinal: u64,
    historical: bool,
) -> Result<Vec<(DurableBodyEvidence, IndexDebt)>> {
    let head = group_head_at(tr, original, latest, ordinal).await?;
    let seed = load_seed(tr, original, &head).await?;
    let leader = historical_admission(tr, original, &seed.members[0])
        .await?
        .original;
    let this = load_ordered_group(tr, &leader).await?.ok_or_else(corrupt)?;
    let refs = this
        .iter()
        .map(|(proof, debt)| (proof, debt))
        .collect::<Vec<_>>();
    let admissions = refs
        .iter()
        .map(|(proof, _)| &proof.admission)
        .collect::<Vec<_>>();
    if seed
        != new_seed(
            &admissions,
            head.session,
            head.ordinal,
            seed.predecessor,
            seed.predecessor_source,
            seed.prior_files,
            seed.prior_bytes,
            seed.prior_shared,
        )?
    {
        return Err(corrupt());
    }
    if !historical {
        let live = live_group_at(tr, &leader).await?;
        if !admission_group_matches(&live, &admissions) {
            return Err(corrupt());
        }
    }
    let marker = if historical {
        directory_overlay::require_archived_frontier_marker_at(tr, &leader, &this).await?
    } else {
        directory_overlay::require_frontier_marker_at(tr, &leader, &this).await?
    };
    require_publication(tr, &leader, &head, &seed, &refs, &marker).await?;
    if ordinal > 0 {
        let previous = group_head_at(tr, original, latest, ordinal - 1).await?;
        let prior_seed = load_seed(tr, original, &previous).await?;
        let Phase::Published { prefix, source, .. } = previous.phase else {
            return Err(corrupt());
        };
        if (seed.predecessor, seed.predecessor_source) != (prefix, source)
            || seed.prior_files
                != prior_seed
                    .prior_files
                    .checked_add(prior_seed.members.len() as u64)
                    .ok_or_else(corrupt)?
            || seed.prior_shared != (prior_seed.prior_shared || prior_seed.shared)
            || seed.prior_bytes
                != prior_seed
                    .prior_bytes
                    .checked_add(prior_seed.bytes)
                    .ok_or_else(corrupt)?
        {
            return Err(corrupt());
        }
        let prior = archived_group_phase_at(tr, original, &previous, &prior_seed).await?;
        require_paged_chain(&[prior, Group::capture(&refs)?])?;
    }
    Ok(this)
}

async fn any_group_with_head(
    tr: &Transaction,
    original: &ActiveFileIntent,
    latest: &Head,
    ordinal: u64,
    historical: bool,
) -> Result<CheckpointGroup> {
    let head = group_head_at(tr, original, latest, ordinal).await?;
    let seed = load_seed(tr, original, &head).await?;
    if !seed.shared {
        return Ok(CheckpointGroup::Typed(
            group_with_head(tr, original, latest, ordinal, historical).await?,
        ));
    }
    let pending = super::super::super::super::shared_records::load_paged_shared_at(
        tr, original, seed.batch, historical,
    )
    .await?;
    let leader = pending.plan().members()[0].intent();
    let group = super::super::super::super::shared_records::PagedSharedGroup::load_at(
        tr, leader, seed.batch, historical,
    )
    .await?;
    group.require_published(tr).await?;
    require_shared_seed(&seed, &head, group.pending())?;
    let summary = Group::capture_shared(&group)?;
    if archived_group_phase_at(tr, original, &head, &seed).await? != summary
        || head.phase
            != published_phase(
                &seed,
                &head,
                digest(&body_value(&phase_key(original, &head, b'b'), &summary)),
                summary.proof,
                &group.publication(),
            )
    {
        return Err(corrupt());
    }
    require_membership_at(tr, original, latest, &head).await?;
    if ordinal > 0 {
        let previous = group_head_at(tr, original, latest, ordinal - 1).await?;
        let prev_seed = load_seed(tr, original, &previous).await?;
        let Phase::Published { prefix, source, .. } = previous.phase else {
            return Err(corrupt());
        };
        if (seed.predecessor, seed.predecessor_source) != (prefix, source)
            || (seed.prior_files, seed.prior_bytes) != prev_seed.totals()?
            || seed.prior_shared != (prev_seed.prior_shared || prev_seed.shared)
        {
            return Err(corrupt());
        }
        require_paged_chain(&[
            archived_group_phase_at(tr, original, &previous, &prev_seed).await?,
            summary,
        ])?;
    }
    Ok(CheckpointGroup::Shared(group))
}
fn shared_seed(
    pending: &super::super::super::super::shared_records::DeferredSharedReservation,
    session: Uuid,
    ordinal: u64,
    predecessor: [u8; 32],
    predecessor_source: [u8; 32],
    prior_files: u64,
    prior_bytes: u64,
    prior_shared: bool,
) -> Result<OriginalGroup> {
    let plan = pending.plan();
    let first = plan.members()[0].intent();
    let bytes = plan.members().iter().try_fold(0u64, |bytes, member| {
        bytes
            .checked_add(member.intent().expected_size)
            .ok_or_else(corrupt)
    })?;
    Ok(OriginalGroup {
        shared: true,
        prior_shared,
        session,
        ordinal,
        batch: plan.group(),
        predecessor,
        predecessor_source,
        scope: scope_for_parts(
            first,
            plan.route,
            plan.index(),
            plan.partition(),
            crate::tape::commands::BATCH_RECORD_BYTES as u32,
            plan.reservation(),
        ),
        start: plan.start_block(),
        end: plan.end_block(),
        bytes,
        prior_files,
        prior_bytes,
        members: plan
            .members()
            .iter()
            .map(|member| Member {
                epoch: member.intent().request_epoch,
                operation: member.intent().operation_id,
                admission: pending.fingerprint(),
            })
            .collect(),
    })
}
fn require_shared_seed(
    seed: &OriginalGroup,
    head: &Head,
    pending: &super::super::super::super::shared_records::DeferredSharedReservation,
) -> Result<()> {
    if *seed
        != shared_seed(
            pending,
            head.session,
            head.ordinal,
            seed.predecessor,
            seed.predecessor_source,
            seed.prior_files,
            seed.prior_bytes,
            seed.prior_shared,
        )?
    {
        return Err(corrupt());
    }
    Ok(())
}
pub(in crate::managed_catalog::reservation::body_admission) async fn shared_member_identity_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
    group: Uuid,
) -> Result<Option<(PagedPrefixProof, u64)>> {
    if load_point(tr, original).await?.is_none() {
        return Ok(None);
    }
    let (head, point) = head_for_member(tr, original).await?;
    let ordinal = group_head_at(tr, original, &head, point.ordinal).await?;
    let seed = load_seed(tr, original, &ordinal).await?;
    if !seed.shared || seed.batch != group {
        return Err(corrupt());
    }
    require_membership_at(tr, original, &head, &ordinal).await?;
    Ok(Some((
        snapshot_with_head(tr, original, &head).await?,
        point.ordinal,
    )))
}
pub(in crate::managed_catalog::reservation::body_admission) async fn require_shared_membership_at(
    tr: &Transaction,
    pending: &super::super::super::super::shared_records::DeferredSharedReservation,
    live: bool,
) -> Result<bool> {
    let first = pending.plan().members()[0].intent();
    if load_point(tr, first).await?.is_none() {
        return Ok(false);
    }
    let (head, point) = head_for_member(tr, first).await?;
    let ordinal = group_head_at(tr, first, &head, point.ordinal).await?;
    let seed = load_seed(tr, first, &ordinal).await?;
    require_shared_seed(&seed, &ordinal, pending)?;
    if matches!(ordinal.phase, Phase::Published { .. }) {
        require_membership_at(tr, first, &head, &ordinal).await?;
    }
    if live {
        if load_head(tr, first).await?.as_ref() != Some(&head) {
            return Err(corrupt());
        }
        for member in pending.plan().members() {
            require_claims_at(tr, member.intent()).await?;
        }
    }
    Ok(true)
}
/// Bind a published shared read or replay to the exact immutable leaf, not
/// only the local body/debt and publication rows. Pending body registration
/// never calls this published-only proof.
pub(in crate::managed_catalog::reservation::body_admission) async fn require_shared_published_body_at(
    tr: &Transaction,
    pending: &super::super::super::super::shared_records::DeferredSharedReservation,
    summary: super::super::super::super::shared_records::SharedGroupSummary,
    marker: &[u8],
) -> Result<()> {
    let first = pending.plan().members()[0].intent();
    let (latest, point) = head_for_member(tr, first).await?;
    let head = group_head_at(tr, first, &latest, point.ordinal).await?;
    let seed = load_seed(tr, first, &head).await?;
    require_shared_seed(&seed, &head, pending)?;
    let summary = Group::capture_shared_parts(pending.plan(), summary)?;
    let body = digest(&body_value(&phase_key(first, &head, b'b'), &summary));
    if archived_group_phase_at(tr, first, &head, &seed).await? != summary
        || head.phase != published_phase(&seed, &head, body, summary.proof, marker)
    {
        return Err(corrupt());
    }
    require_membership_at(tr, first, &latest, &head).await
}
#[cfg(test)]
pub(in crate::managed_catalog::reservation::body_admission) async fn fixture_damage_shared_body_leaf(
    tr: &Transaction,
    original: &ActiveFileIntent,
) {
    let (latest, point) = head_for_member(tr, original).await.unwrap();
    let head = group_head_at(tr, original, &latest, point.ordinal)
        .await
        .unwrap();
    let seed = load_seed(tr, original, &head).await.unwrap();
    assert!(seed.shared);
    let key = phase_key(original, &head, b'b');
    let mut raw = tr.get(&key, false).await.unwrap().unwrap().to_vec();
    let last = raw.last_mut().unwrap();
    *last ^= 1;
    tr.set(&key, &raw);
}
pub(in crate::managed_catalog::reservation::body_admission) async fn require_initial_shared_at(
    tr: &Transaction,
    pending: &super::super::super::super::shared_records::DeferredSharedReservation,
) -> Result<bool> {
    if !require_current_shared_at(tr, pending).await? {
        return Ok(false);
    }
    let first = pending.plan().members()[0].intent();
    let head = load_head(tr, first).await?.ok_or_else(corrupt)?;
    if head.ordinal != 0 {
        return Err(corrupt());
    }
    Ok(true)
}
pub(in crate::managed_catalog::reservation::body_admission) async fn require_current_shared_at(
    tr: &Transaction,
    pending: &super::super::super::super::shared_records::DeferredSharedReservation,
) -> Result<bool> {
    if !require_shared_membership_at(tr, pending, true).await? {
        return Ok(false);
    }
    let first = pending.plan().members()[0].intent();
    let head = load_head(tr, first).await?.ok_or_else(corrupt)?;
    let seed = load_seed(tr, first, &head).await?;
    require_shared_seed(&seed, &head, pending)?;
    Ok(true)
}
pub(in crate::managed_catalog::reservation::body_admission) async fn prepare_shared_registered_at(
    tr: &Transaction,
    group: &super::super::super::super::shared_records::PagedSharedGroup,
) -> Result<()> {
    let first = group.plan().members()[0].intent();
    let head = load_head(tr, first).await?.ok_or_else(corrupt)?;
    let seed = load_seed(tr, first, &head).await?;
    require_shared_seed(&seed, &head, group.pending())?;
    let summary = Group::capture_shared(group)?;
    if head.ordinal == 0 {
        require_paged_chain(std::slice::from_ref(&summary))?;
    } else {
        let prior = group_head_at(tr, first, &head, head.ordinal - 1).await?;
        let prior_seed = load_seed(tr, first, &prior).await?;
        require_paged_chain(&[
            archived_group_phase_at(tr, first, &prior, &prior_seed).await?,
            summary.clone(),
        ])?;
    }
    let key = phase_key(first, &head, b'b');
    let value = body_value(&key, &summary);
    if head.phase != Phase::Reserved
        || tr.get(&key, false).await?.is_some()
        || tr
            .get(&phase_key(first, &head, b'p'), false)
            .await?
            .is_some()
    {
        return Err(corrupt());
    }
    let mut next = head;
    next.phase = Phase::Registered {
        body: digest(&value),
    };
    let hkey = head_key(first);
    let hvalue = encode(&hkey, &next)?;
    tr.set(&key, &value);
    tr.set(&hkey, &hvalue);
    Ok(())
}
pub(in crate::managed_catalog::reservation::body_admission) async fn prepare_shared_publication_at(
    tr: &Transaction,
    group: &super::super::super::super::shared_records::PagedSharedGroup,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let first = group.plan().members()[0].intent();
    let mut head = load_head(tr, first).await?.ok_or_else(corrupt)?;
    let seed = load_seed(tr, first, &head).await?;
    require_shared_seed(&seed, &head, group.pending())?;
    let summary = Group::capture_shared(group)?;
    let bkey = phase_key(first, &head, b'b');
    let body_raw = body_value(&bkey, &summary);
    let body = digest(&body_raw);
    let key = phase_key(first, &head, b'p');
    if head.phase != (Phase::Registered { body })
        || tr.get(&bkey, false).await?.as_deref() != Some(body_raw.as_slice())
        || tr.get(&key, false).await?.is_some()
    {
        return Err(corrupt());
    }
    head.phase = published_phase(&seed, &head, body, summary.proof, &group.publication());
    let value = encode(&key, &head.phase)?;
    let mut rows = append_member_rows(tr, first, &mut head).await?;
    let hkey = head_key(first);
    let hvalue = encode(&hkey, &head)?;
    rows.extend([(key, value), (hkey, hvalue)]);
    Ok(rows)
}
/// Remove only an ordinal-zero reservation with no registered/published
/// group or MMR leaf. The caller separately forbids a physical issue and
/// releases all original member claims in this same transaction.
pub(in crate::managed_catalog::reservation::body_admission) async fn cancel_shared_first_at(
    tr: &Transaction,
    pending: &super::super::super::super::shared_records::DeferredSharedReservation,
) -> Result<()> {
    if !require_initial_shared_at(tr, pending).await? {
        return Err(corrupt());
    }
    let first = pending.plan().members()[0].intent();
    let head = load_head(tr, first).await?.ok_or_else(corrupt)?;
    let seed = load_seed(tr, first, &head).await?;
    checkpoint::require_no_unregistered_checkpoint_at(tr, first).await?;
    if head.phase != Phase::Reserved
        || !head.peaks.is_empty()
        || tr
            .get(&archive_key(first, head.session), false)
            .await?
            .is_some()
        || tr
            .get(&phase_key(first, &head, b'b'), false)
            .await?
            .is_some()
        || tr
            .get(&phase_key(first, &head, b'p'), false)
            .await?
            .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    for (position, member) in seed.members.iter().enumerate() {
        let key = point_key(first, member);
        let raw = tr.get(&key, false).await?.ok_or_else(corrupt)?;
        if decode::<MemberPoint>(&key, &raw)? != point(&head, position, member) {
            return Err(corrupt());
        }
        tr.clear(&key);
    }
    tr.clear(&phase_key(first, &head, b'r'));
    tr.clear(&head_key(first));
    Ok(())
}

pub(in crate::managed_catalog::reservation::body_admission) async fn reserve_shared_first_at(
    tr: &Transaction,
    pending: &super::super::super::super::shared_records::DeferredSharedReservation,
) -> Result<()> {
    let first = pending.plan().members()[0].intent();
    if load_head(tr, first).await?.is_some() {
        return Err(CatalogError::PoolBusy);
    }
    let seed = shared_seed(
        pending,
        pending.plan().group(),
        0,
        [0; 32],
        [0; 32],
        0,
        0,
        false,
    )?;
    install_seed(tr, first, seed, Vec::new(), &[]).await
}

pub(in crate::managed_catalog::reservation::body_admission) async fn reserve_shared_next_at(
    tr: &Transaction,
    pending: &super::super::super::super::shared_records::DeferredSharedReservation,
    prior: &PublishedDeferredGroup,
) -> Result<()> {
    let plan = pending.plan();
    let first = plan.members()[0].intent();
    let head = load_head(tr, &prior.leader).await?.ok_or_else(corrupt)?;
    let proof = snapshot_with_head(tr, &prior.leader, &head).await?;
    any_group_with_head(tr, &prior.leader, &head, head.ordinal, false).await?;
    let namespace = volume_write_binding::require_deferred_checkpoint_writer_at(
        tr,
        &first.library_serial,
        plan.route,
        first.owner_epoch,
        first.volume_id,
        plan.reservation(),
    )
    .await?;
    if namespace != first.namespace {
        return Err(CatalogError::OwnerFenced);
    }
    volume_write_binding::require_execution_at(tr, namespace, first.volume_id, first.owner_epoch)
        .await?;
    checkpoint::require_no_unregistered_checkpoint_at(tr, &prior.leader).await?;
    ManagedCatalog::verify_reserved_append_tail_at(
        tr,
        &first.library_serial,
        plan.route,
        first.owner_epoch,
        proof.base,
        proof.start,
    )
    .await?;
    if prior.leader != proof.first_leader
        || prior.base != committed(proof.base)
        || prior.end != proof.end
        || prior.source != proof.source_proof
        || prior.after != proof.after
        || prior.reservation != plan.reservation()
        || prior.group_count != proof.group_count
        || prior.files as u64 != proof.files
        || prior.bytes != proof.bytes
        || plan.start_block() != proof.end
        || plan.index() != proof.base
    {
        return Err(CatalogError::PoolBusy);
    }
    let seed = shared_seed(
        pending,
        head.session,
        proof.group_count,
        proof.prefix,
        proof.source_proof,
        proof.files,
        proof.bytes,
        proof.has_shared,
    )?;
    let prev_seed = load_seed(tr, &prior.leader, &head).await?;
    if seed.scope != prev_seed.scope || seed.batch == prev_seed.batch {
        return Err(corrupt());
    }
    install_seed(tr, first, seed, head.peaks, &[]).await
}

async fn head_for_member(
    tr: &Transaction,
    original: &ActiveFileIntent,
) -> Result<(Head, MemberPoint)> {
    let point = load_point(tr, original).await?.ok_or_else(corrupt)?;
    let (active, archived) = futures_util::try_join!(load_head(tr, original), async {
        Ok::<_, CatalogError>(tr.get(&archive_key(original, point.session), false).await?)
    })?;
    let head = if let Some(active) = active.filter(|head| head.session == point.session) {
        if archived.is_some() {
            return Err(corrupt());
        }
        active
    } else {
        decode::<Head>(
            &archive_key(original, point.session),
            &archived.ok_or_else(corrupt)?,
        )?
    };
    if head.session != point.session {
        return Err(corrupt());
    }
    let group = group_head_at(tr, original, &head, point.ordinal).await?;
    let seed = load_seed(tr, original, &group).await?;
    if point.seed != group.seed
        || seed
            .members
            .get(point.position as usize)
            .is_none_or(|member| {
                member.epoch != original.request_epoch
                    || member.operation != original.operation_id
                    || member.admission != point.admission
            })
    {
        return Err(corrupt());
    }
    Ok((head, point))
}

/// Classify the exact first original. A first shared group can itself be
/// pending, in which case its original must be recovered before any checkpoint.
pub(in crate::managed_catalog::reservation::body_admission) async fn initial_shared_group_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
) -> Result<Option<(Uuid, bool)>> {
    if load_point(tr, leader).await?.is_none() {
        return Ok(None);
    }
    let (head, point) = head_for_member(tr, leader).await?;
    if point.ordinal != 0 || point.position != 0 {
        return Ok(None);
    }
    let first = group_head_at(tr, leader, &head, 0).await?;
    let seed = load_seed(tr, leader, &first).await?;
    if !seed.shared {
        return Ok(None);
    }
    let pending = !matches!(first.phase, Phase::Published { .. });
    if pending {
        let original = super::super::super::super::shared_records::load_paged_shared_at(
            tr, leader, seed.batch, false,
        )
        .await?;
        require_shared_seed(&seed, &first, &original)?;
        if original.plan().members()[0].intent() != leader {
            return Err(corrupt());
        }
    } else if published_seed_leader(tr, leader, &first, &seed).await?.0 != *leader {
        return Err(corrupt());
    }
    Ok(Some((seed.batch, pending)))
}

/// Active, wholly published prefix. No earlier original is retired merely
/// because a later group has published.
pub(in crate::managed_catalog::reservation::body_admission) async fn checkpoint_head_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
) -> Result<PagedPrefixProof> {
    let head = load_head(tr, leader).await?.ok_or_else(corrupt)?;
    if tr
        .get(&archive_key(leader, head.session), false)
        .await?
        .is_some()
    {
        return Err(corrupt());
    }
    let proof = snapshot_with_head(tr, leader, &head).await?;
    if proof.first_leader != *leader {
        return Err(corrupt());
    }
    Ok(proof)
}

pub(in crate::managed_catalog::reservation::body_admission) async fn checkpoint_prefix_for_member_at(
    tr: &Transaction,
    member: &ActiveFileIntent,
) -> Result<(PagedPrefixProof, u64)> {
    let (head, point) = head_for_member(tr, member).await?;
    Ok((snapshot_with_head(tr, member, &head).await?, point.ordinal))
}

/// Each caller uses one bounded group read/transaction. During phased
/// retirement the explicit historical flag is authorized by the exact cursor.
pub(in crate::managed_catalog::reservation::body_admission) enum CheckpointGroup {
    Typed(Vec<(DurableBodyEvidence, IndexDebt)>),
    Shared(super::super::super::super::shared_records::PagedSharedGroup),
}

pub(in crate::managed_catalog::reservation::body_admission) async fn checkpoint_any_group_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    ordinal: u64,
    expected: &PagedPrefixProof,
    historical: bool,
) -> Result<CheckpointGroup> {
    let (head, point) = head_for_member(tr, leader).await?;
    if point.ordinal != 0
        || point.position != 0
        || snapshot_with_head(tr, leader, &head).await? != *expected
        || expected.first_leader != *leader
    {
        return Err(corrupt());
    }
    any_group_with_head(tr, leader, &head, ordinal, historical).await
}

pub(in crate::managed_catalog::reservation::body_admission) async fn checkpoint_group_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    ordinal: u64,
    expected: &PagedPrefixProof,
    historical: bool,
) -> Result<Vec<(DurableBodyEvidence, IndexDebt)>> {
    let (head, point) = head_for_member(tr, leader).await?;
    if point.ordinal != 0
        || point.position != 0
        || snapshot_with_head(tr, leader, &head).await? != *expected
        || expected.first_leader != *leader
    {
        return Err(corrupt());
    }
    group_with_head(tr, leader, &head, ordinal, historical).await
}

pub(in crate::managed_catalog::reservation::body_admission) async fn checkpoint_group_for_member_at(
    tr: &Transaction,
    member: &ActiveFileIntent,
    historical: bool,
) -> Result<(Vec<(DurableBodyEvidence, IndexDebt)>, PagedPrefixProof, u64)> {
    let (head, point) = head_for_member(tr, member).await?;
    let proof = snapshot_with_head(tr, member, &head).await?;
    let group = group_with_head(tr, member, &head, point.ordinal, historical).await?;
    let saved = group.get(point.position as usize).ok_or_else(corrupt)?;
    if saved.0.admission.original != *member
        || digest(&saved.0.admission.encode()) != point.admission
    {
        return Err(corrupt());
    }
    Ok((group, proof, point.ordinal))
}

pub(in crate::managed_catalog::reservation::body_admission) async fn archive_confirmed_prefix_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    expected: &PagedPrefixProof,
) -> Result<()> {
    let proof = checkpoint_head_at(tr, leader).await?;
    if proof != *expected {
        return Err(corrupt());
    }
    let head = load_head(tr, leader).await?.ok_or_else(corrupt)?;
    let key = archive_key(leader, head.session);
    let value = encode(&key, &head)?;
    tr.set(&key, &value);
    tr.clear(&head_key(leader));
    Ok(())
}

/// A finalized cursor is valid only with the corresponding exact archived
/// root, never a live head which happens to have the same published prefix.
pub(in crate::managed_catalog::reservation::body_admission) async fn require_confirmed_archive_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    expected: &PagedPrefixProof,
) -> Result<()> {
    let active = load_head(tr, leader).await?;
    if active.is_some_and(|head| head.session == expected.session) {
        return Err(corrupt());
    }
    let key = archive_key(leader, expected.session);
    let head: Head = decode(&key, &tr.get(&key, false).await?.ok_or_else(corrupt)?)?;
    if snapshot_with_head(tr, leader, &head).await? != *expected || expected.first_leader != *leader
    {
        return Err(corrupt());
    }
    Ok(())
}

async fn prefix_with_head(
    tr: &Transaction,
    original: &ActiveFileIntent,
    latest: &Head,
    historical: bool,
) -> Result<(Vec<(DurableBodyEvidence, IndexDebt)>, PagedPrefixProof)> {
    // Legacy single-transaction callers stay deliberately bounded until
    // replaced by the page-oriented checkpoint/retirement boundary.
    if latest.ordinal > 1 {
        return Err(CatalogError::PoolBusy);
    }
    let proof = snapshot_with_head(tr, original, latest).await?;
    let mut members = Vec::new();
    for ordinal in 0..proof.group_count {
        members.extend(group_with_head(tr, original, latest, ordinal, historical).await?);
    }
    Ok((members, proof))
}

pub(in crate::managed_catalog::reservation::body_admission) async fn load_published_prefix_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
) -> Result<(Vec<(DurableBodyEvidence, IndexDebt)>, PagedPrefixProof)> {
    let head = load_head(tr, original).await?.ok_or_else(corrupt)?;
    let point = load_point(tr, original).await?.ok_or_else(corrupt)?;
    if point.session != head.session
        || tr
            .get(&archive_key(original, head.session), false)
            .await?
            .is_some()
    {
        return Err(corrupt());
    }
    let result = prefix_with_head(tr, original, &head, false).await?;
    require_requested_member(&result.0, original, &point)?;
    require_exact_prefix_claims(tr, original, &result.0).await?;
    Ok(result)
}

/// Authenticate the retired prefix identity captured by a settled checkpoint.
/// Individual object history still verifies its original members separately.
pub(in crate::managed_catalog::reservation::body_admission) async fn require_archived_prefix_identity_at(
    tr: &Transaction,
    first_leader: &BodyAppendAdmission,
    expected_prefix: Option<[u8; 32]>,
    expected_source: [u8; 32],
    groups: u64,
) -> Result<()> {
    let original = &first_leader.original;
    let (head, point) = head_for_member(tr, original).await?;
    let active = load_head(tr, original).await?;
    let proof = snapshot_with_head(tr, original, &head).await?;
    if !first_leader.paged_visibility
        || point.ordinal != 0
        || point.position != 0
        || point.admission != digest(&first_leader.encode())
        || active.is_some_and(|head| head.session == point.session)
        || proof.first_leader != *original
        || proof.group_count != groups
        || proof.source_proof != expected_source
        || expected_prefix.is_some_and(|prefix| prefix != proof.prefix)
    {
        return Err(corrupt());
    }
    Ok(())
}

/// Recompute the compact archived phase from its exact retained group
/// record, without loading any individual original debt or live Q.
async fn archived_group_phase_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
    head: &Head,
    seed: &OriginalGroup,
) -> Result<Group> {
    let Phase::Published {
        body,
        marker,
        prefix,
        source,
    } = head.phase
    else {
        return Err(corrupt());
    };
    let key = phase_key(original, head, b'b');
    let raw = tr.get(&key, false).await?.ok_or_else(corrupt)?;
    if raw.len() != 32 + GROUP_BYTES || digest(&raw) != body {
        return Err(corrupt());
    }
    let group = decode_group(&raw[32..])?;
    let first = seed.members.first().ok_or_else(corrupt)?;
    if raw.as_ref() != body_value(&key, &group).as_slice()
        || group.scope != seed.scope
        || group.batch != seed.batch
        || group.epoch != first.epoch
        || group.operation != first.operation
        || group.start != seed.start
        || group.end != seed.end
        || group.bytes != seed.bytes
        || group.files != seed.members.len()
        || published_prefix(seed, head, body, marker) != prefix
        || cumulative_source(seed, group.proof) != source
    {
        return Err(corrupt());
    }
    Ok(group)
}

pub(in crate::managed_catalog::reservation::body_admission) async fn load_checkpoint_prefix_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
) -> Result<Option<(Vec<(DurableBodyEvidence, IndexDebt)>, PagedPrefixProof)>> {
    let point = load_point(tr, original).await?.ok_or_else(corrupt)?;
    let active = load_head(tr, original).await?;
    let key = archive_key(original, point.session);
    let archived = tr.get(&key, false).await?;
    if let Some(head) = active.filter(|head| head.session == point.session) {
        if archived.is_some() {
            return Err(corrupt());
        }
        if !matches!(head.phase, Phase::Published { .. }) {
            return if head.ordinal == 0 {
                Ok(None)
            } else {
                Err(CatalogError::PoolBusy)
            };
        }
        let result = prefix_with_head(tr, original, &head, false).await?;
        require_requested_member(&result.0, original, &point)?;
        return Ok(Some(result));
    }
    let head: Head = decode(&key, &archived.ok_or_else(corrupt)?)?;
    if head.session != point.session {
        return Err(corrupt());
    }
    let result = prefix_with_head(tr, original, &head, true).await?;
    require_requested_member(&result.0, original, &point)?;
    Ok(Some(result))
}

/// Controlled prefix boundary only; no such range read is on WRITE or
/// segment proof admission. Reject unrepresented original Q/admission rows.
async fn require_exact_prefix_claims(
    tr: &Transaction,
    original: &ActiveFileIntent,
    members: &[(DurableBodyEvidence, IndexDebt)],
) -> Result<()> {
    let prefix = volume_prefix(original);
    let claims = super::super::super::super::super::volume_prefix(
        original.volume_id,
        original.volume_generation,
    );
    let upgraded = super::super::super::super::super::upgraded_prefix(
        original.volume_id,
        original.volume_generation,
    );
    let count = members.len();
    let (rows, claims, upgrades) = futures_util::try_join!(
        read_page(tr, &prefix, None, count, false),
        read_page(tr, &claims, None, count, false),
        read_page(tr, &upgraded, None, 1, false)
    )?;
    if rows.next.is_some()
        || claims.next.is_some()
        || rows.items.len() != count
        || claims.items.len() != count
        || !upgrades.items.is_empty()
    {
        return Err(corrupt());
    }
    for (proof, _) in members {
        let member = &proof.admission.original;
        if !rows
            .items
            .iter()
            .any(|(k, v)| *k == record_key(member) && *v == proof.admission.encode())
            || !claims.items.iter().any(|(k, v)| {
                *k == super::super::super::super::super::volume_key(member)
                    && v.as_slice() == member.namespace.as_bytes()
            })
        {
            return Err(corrupt());
        }
    }
    Ok(())
}

fn require_requested_member(
    members: &[(DurableBodyEvidence, IndexDebt)],
    original: &ActiveFileIntent,
    point: &MemberPoint,
) -> Result<()> {
    let mut groups = members.chunk_by(|a, b| a.0.admission.batch == b.0.admission.batch);
    let group = groups.nth(point.ordinal as usize).ok_or_else(corrupt)?;
    let member = group.get(point.position as usize).ok_or_else(corrupt)?;
    if member.0.admission.original != *original
        || digest(&member.0.admission.encode()) != point.admission
    {
        return Err(corrupt());
    }
    Ok(())
}

pub(in crate::managed_catalog::reservation::body_admission) async fn retire_prefix_at(
    tr: &Transaction,
    members: &[(DurableBodyEvidence, IndexDebt)],
    root: [u8; 32],
) -> Result<()> {
    let original = &members.first().ok_or_else(corrupt)?.0.admission.original;
    let (saved, proof) = load_published_prefix_at(tr, original).await?;
    require_same_group(members, &saved)?;
    if proof.prefix != root {
        return Err(corrupt());
    }
    let head = load_head(tr, original).await?.ok_or_else(corrupt)?;
    let key = archive_key(original, head.session);
    if tr.get(&key, false).await?.is_some() {
        return Err(corrupt());
    }
    let value = encode(&key, &head)?;
    tr.set(&key, &value);
    tr.clear(&head_key(original));
    Ok(())
}

/// Verify that the exact active head covers all original groups of the
/// controlled physical checkpoint. This also accepts a single not-yet-visible
/// original during its own recovery; later incomplete originals stay fenced.
pub(in crate::managed_catalog::reservation::body_admission) async fn require_checkpoint_groups_at(
    tr: &Transaction,
    expected: &[Vec<&BodyAppendAdmission>],
) -> Result<()> {
    // This is the legacy all-at-once checker, never the scalable page path.
    if expected.len() > 2 {
        return Err(CatalogError::PoolBusy);
    }
    let first = expected
        .first()
        .and_then(|group| group.first())
        .ok_or_else(corrupt)?;
    let head = load_head(tr, &first.original).await?.ok_or_else(corrupt)?;
    if head.ordinal.checked_add(1) != Some(expected.len() as u64) {
        return Err(corrupt());
    }
    for (ordinal, group) in expected.iter().enumerate() {
        let descriptor = group_head_at(tr, &first.original, &head, ordinal as u64).await?;
        let seed = load_seed(tr, &first.original, &descriptor).await?;
        if seed
            != new_seed(
                group,
                descriptor.session,
                descriptor.ordinal,
                seed.predecessor,
                seed.predecessor_source,
                seed.prior_files,
                seed.prior_bytes,
                seed.prior_shared,
            )?
        {
            return Err(corrupt());
        }
        let live = live_group_at(tr, &group[0].original).await?;
        if !admission_group_matches(&live, group) {
            return Err(corrupt());
        }
    }
    Ok(())
}

/// Explicit controlled second admission; do not enable the ordinary selector.
/// The actor has independently checked its retained local physical witness.
pub(in crate::managed_catalog) async fn reserve_next_at(
    tr: &Transaction,
    admissions: &[&BodyAppendAdmission],
    prior: &PublishedDeferredGroup,
) -> Result<()> {
    let first = admissions.first().ok_or_else(corrupt)?;
    let head = load_head(tr, &prior.leader).await?.ok_or_else(corrupt)?;
    let proof = snapshot_with_head(tr, &prior.leader, &head).await?;
    any_group_with_head(tr, &prior.leader, &head, head.ordinal, false).await?;
    let namespace = volume_write_binding::require_deferred_checkpoint_writer_at(
        tr,
        &first.original.library_serial,
        first.route,
        first.original.owner_epoch,
        first.original.volume_id,
        first.reservation,
    )
    .await?;
    if namespace != first.original.namespace {
        return Err(CatalogError::OwnerFenced);
    }
    volume_write_binding::require_execution_at(
        tr,
        namespace,
        first.original.volume_id,
        first.original.owner_epoch,
    )
    .await?;
    checkpoint::require_no_unregistered_checkpoint_at(tr, &prior.leader).await?;
    ManagedCatalog::verify_reserved_append_tail_at(
        tr,
        &first.original.library_serial,
        first.route,
        first.original.owner_epoch,
        proof.base,
        proof.start,
    )
    .await?;
    if prior.leader != proof.first_leader
        || prior.base != committed(proof.base)
        || prior.end != proof.end
        || prior.source != proof.source_proof
        || prior.after != proof.after
        || prior.reservation != first.reservation
        || prior.group_count != proof.group_count
        || prior.files as u64 != proof.files
        || prior.bytes != proof.bytes
        || first.start_block != proof.end
        || first.index != proof.base
    {
        return Err(CatalogError::PoolBusy);
    }
    let prior_seed = load_seed(tr, &prior.leader, &head).await?;
    let seed = new_seed(
        admissions,
        head.session,
        proof.group_count,
        proof.prefix,
        proof.source_proof,
        proof.files,
        proof.bytes,
        proof.has_shared,
    )?;
    if seed.scope != prior_seed.scope || seed.batch == prior_seed.batch {
        return Err(corrupt());
    }
    install_seed(tr, &first.original, seed, head.peaks, admissions).await
}

fn committed(base: ActiveIndexIdentity) -> crate::ltfs::volume::CommittedIndexConstruct {
    crate::ltfs::volume::CommittedIndexConstruct {
        volume_uuid: base.volume_uuid,
        generation: base.generation,
        location: base.location,
        sha256: base.sha256,
        incremental: base.incremental,
    }
}

pub(in crate::managed_catalog::reservation::body_admission) async fn pending_first_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
) -> Result<ActiveFileIntent> {
    let head = load_head(tr, original).await?.ok_or_else(corrupt)?;
    let latest = load_seed(tr, original, &head).await?;
    let latest_leader = if latest.shared {
        let pending = super::super::super::super::shared_records::load_paged_shared_at(
            tr,
            original,
            latest.batch,
            false,
        )
        .await?;
        require_shared_membership_at(tr, &pending, true).await?;
        pending.plan().members()[0].intent().clone()
    } else {
        let leader = read_admission(tr, original, &latest.members[0])
            .await?
            .original;
        live_group_at(tr, &leader).await?;
        leader
    };
    if head.ordinal == 0 {
        return Ok(latest_leader);
    }
    let first = group_head_at(tr, original, &head, 0).await?;
    let seed = load_seed(tr, original, &first).await?;
    Ok(published_seed_leader(tr, original, &first, &seed).await?.0)
}

pub(in crate::managed_catalog::reservation::body_admission) async fn occupied_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
) -> Result<u64> {
    let head = load_head(tr, original).await?.ok_or_else(corrupt)?;
    let seed = load_seed(tr, original, &head).await?;
    let count = if seed.shared {
        let pending = super::super::super::super::shared_records::load_paged_shared_at(
            tr, original, seed.batch, false,
        )
        .await?;
        require_shared_membership_at(tr, &pending, true).await?;
        pending.plan().members().len()
    } else {
        let leader = read_admission(tr, original, &seed.members[0])
            .await?
            .original;
        live_group_at(tr, &leader).await?.len()
    };
    seed.prior_files
        .checked_add(count as u64)
        .ok_or_else(corrupt)
}

async fn pending_with_head(
    tr: &Transaction,
    original: &ActiveFileIntent,
    active: &Head,
) -> Result<Option<(ActiveFileIntent, Head, PagedPrefixProof)>> {
    if active.ordinal == 0 || matches!(active.phase, Phase::Published { .. }) {
        return Ok(None);
    }
    let seed = load_seed(tr, original, active).await?;
    let latest = if seed.shared {
        let shared = super::super::super::super::shared_records::load_paged_shared_at(
            tr, original, seed.batch, false,
        )
        .await?;
        require_shared_seed(&seed, active, &shared)?;
        require_shared_membership_at(tr, &shared, true).await?;
        shared.plan().members()[0].intent().clone()
    } else {
        let latest = read_admission(tr, original, &seed.members[0])
            .await?
            .original;
        live_group_at(tr, &latest).await?;
        latest
    };
    let mut preceding = group_head_at(tr, original, active, active.ordinal - 1).await?;
    preceding.peaks = active.peaks.clone();
    let proof = snapshot_with_head(tr, original, &preceding).await?;
    if proof.group_count != active.ordinal
        || seed.predecessor != proof.prefix
        || seed.predecessor_source != proof.source_proof
        || seed.prior_files != proof.files
        || seed.prior_bytes != proof.bytes
        || seed.prior_shared != proof.has_shared
        || seed.start != proof.end
        || seed.scope != proof.scope
    {
        return Err(corrupt());
    }
    Ok(Some((latest, preceding, proof)))
}

pub(in crate::managed_catalog::reservation::body_admission) async fn pending_recovery_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
) -> Result<Option<(ActiveFileIntent, PagedPrefixProof)>> {
    let Some(point) = load_point(tr, original).await? else {
        return Ok(None);
    };
    let Some(head) = load_head(tr, original).await? else {
        return Ok(None);
    };
    if point.session != head.session {
        if tr
            .get(&archive_key(original, point.session), false)
            .await?
            .is_none()
        {
            return Err(corrupt());
        }
        return Ok(None);
    }
    if tr
        .get(&archive_key(original, point.session), false)
        .await?
        .is_some()
    {
        return Err(corrupt());
    }
    if load_seed(tr, original, &head).await?.shared
        && !matches!(head.phase, Phase::Published { .. })
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(pending_with_head(tr, original, &head)
        .await?
        .map(|(latest, _, proof)| (latest, proof)))
}

/// An unpublished shared tail is discovered only through its exact active
/// paged head, never by scanning a separate shared reservation range.
pub(in crate::managed_catalog::reservation::body_admission) async fn pending_shared_recovery_at(
    tr: &Transaction,
    first: &ActiveFileIntent,
) -> Result<
    Option<(
        super::super::super::super::shared_records::DeferredSharedReservation,
        PagedPrefixProof,
    )>,
> {
    let Some(point) = load_point(tr, first).await? else {
        return Ok(None);
    };
    let Some(head) = load_head(tr, first).await? else {
        return Ok(None);
    };
    if point.session != head.session {
        if tr
            .get(&archive_key(first, point.session), false)
            .await?
            .is_none()
        {
            return Err(corrupt());
        }
        return Ok(None);
    }
    if head.ordinal == 0 || matches!(head.phase, Phase::Published { .. }) {
        return Ok(None);
    }
    let seed = load_seed(tr, first, &head).await?;
    if !seed.shared {
        return Ok(None);
    }
    let (latest, _, proof) = pending_with_head(tr, first, &head)
        .await?
        .ok_or_else(corrupt)?;
    if proof.first_leader != *first
        || tr
            .get(&archive_key(first, head.session), false)
            .await?
            .is_some()
    {
        return Err(corrupt());
    }
    let shared = super::super::super::super::shared_records::load_paged_shared_at(
        tr, &latest, seed.batch, false,
    )
    .await?;
    require_shared_seed(&seed, &head, &shared)?;
    checkpoint::require_no_unregistered_checkpoint_at(tr, first).await?;
    checkpoint::require_no_unregistered_checkpoint_at(tr, &latest).await?;
    Ok(Some((shared, proof)))
}

pub(in crate::managed_catalog::reservation::body_admission) async fn pending_predecessor_any_group_at(
    tr: &Transaction,
    pending_leader: &ActiveFileIntent,
    ordinal: u64,
    expected: &PagedPrefixProof,
) -> Result<CheckpointGroup> {
    let head = load_head(tr, pending_leader).await?.ok_or_else(corrupt)?;
    let (latest, preceding, proof) = pending_with_head(tr, pending_leader, &head)
        .await?
        .ok_or_else(corrupt)?;
    if latest != *pending_leader || proof != *expected || ordinal >= proof.group_count {
        return Err(corrupt());
    }
    let group = any_group_with_head(tr, pending_leader, &preceding, ordinal, false).await?;
    let leader = match &group {
        CheckpointGroup::Typed(members) => {
            &members.first().ok_or_else(corrupt)?.0.admission.original
        }
        CheckpointGroup::Shared(shared) => {
            shared.require_uncheckpointed_at(tr).await?;
            shared.plan().members()[0].intent()
        }
    };
    checkpoint::require_no_unregistered_checkpoint_at(tr, leader).await?;
    Ok(group)
}

/// Replay one authenticated predecessor into the in-memory working index.
/// Shared members keep their logical layout; only physical verification uses
/// one extent and digest per actual packed record.
pub(in crate::managed_catalog::reservation::body_admission) fn replay_pending_predecessor(
    group: CheckpointGroup,
    base: ActiveIndexIdentity,
    working: LtfsIndex,
    bodies: &mut Vec<(Extent, [u8; 32])>,
) -> TapeResult<(LtfsIndex, u64)> {
    match group {
        CheckpointGroup::Typed(members) => {
            let files = members.iter().map(|(_, debt)| debt.added_files()).sum();
            let working = super::super::checkpoint_common::replay_paged_group(
                &members, base, working, bodies,
            )
            .map_err(|e| TapeError::Catalog(e.to_string()))?;
            Ok((working, files))
        }
        CheckpointGroup::Shared(shared) => {
            let files = shared.plan().members().len() as u64;
            bodies.extend(
                super::super::super::super::shared_records::shared_physical_records(
                    shared.plan(),
                    shared.proof(),
                )?,
            );
            Ok((
                shared
                    .replay(working)
                    .map_err(|e| TapeError::Catalog(e.to_string()))?,
                files,
            ))
        }
    }
}

pub(in crate::managed_catalog::reservation::body_admission) async fn pending_predecessor_group_at(
    tr: &Transaction,
    pending_leader: &ActiveFileIntent,
    ordinal: u64,
    expected: &PagedPrefixProof,
) -> Result<Vec<(DurableBodyEvidence, IndexDebt)>> {
    let head = load_head(tr, pending_leader).await?.ok_or_else(corrupt)?;
    let (latest, preceding, proof) = pending_with_head(tr, pending_leader, &head)
        .await?
        .ok_or_else(corrupt)?;
    if latest != *pending_leader || proof != *expected || ordinal >= proof.group_count {
        return Err(corrupt());
    }
    group_with_head(tr, pending_leader, &preceding, ordinal, false).await
}

/// Validate one bounded range page of the exact original admission or reverse
/// Q union against the immutable published root before physical issue. The
/// caller advances the exclusive raw key and checks the total count, separately
/// for both keyspaces. Every page reauthenticates the same active head.
pub(in crate::managed_catalog::reservation::body_admission) async fn validate_checkpoint_claim_page_at(
    tr: &Transaction,
    expected: &PagedPrefixProof,
    reverse: bool,
    after: Option<&[u8]>,
) -> Result<(Option<Vec<u8>>, u64)> {
    let original = &expected.first_leader;
    let head = load_head(tr, original).await?.ok_or_else(corrupt)?;
    if snapshot_with_head(tr, original, &head).await? != *expected {
        return Err(corrupt());
    }
    validate_claim_page_at(tr, &head, expected, reverse, after).await
}

/// Same exact claim-page proof for an active unpublished tail. The preceding
/// root excludes that tail, but every page authenticates its exact active
/// reservation as well as every earlier published group. The caller counts
/// the full union including the pending group's bounded members.
pub(in crate::managed_catalog::reservation::body_admission) async fn validate_pending_claim_page_at(
    tr: &Transaction,
    pending_leader: &ActiveFileIntent,
    expected: &PagedPrefixProof,
    reverse: bool,
    after: Option<&[u8]>,
) -> Result<(Option<Vec<u8>>, u64)> {
    let head = load_head(tr, pending_leader).await?.ok_or_else(corrupt)?;
    let (latest, _, proof) = pending_with_head(tr, pending_leader, &head)
        .await?
        .ok_or_else(corrupt)?;
    if latest != *pending_leader || proof != *expected {
        return Err(corrupt());
    }
    validate_claim_page_at(tr, &head, expected, reverse, after).await
}

async fn validate_claim_page_at(
    tr: &Transaction,
    head: &Head,
    expected: &PagedPrefixProof,
    reverse: bool,
    after: Option<&[u8]>,
) -> Result<(Option<Vec<u8>>, u64)> {
    let original = &expected.first_leader;
    let key_prefix = if reverse {
        super::super::super::super::super::volume_prefix(
            original.volume_id,
            original.volume_generation,
        )
    } else {
        volume_prefix(original)
    };
    if after.is_some_and(|key| {
        (!reverse && key.len() != key_prefix.len() + 16 && key.len() != key_prefix.len() + 24)
            || (reverse && key.len() != key_prefix.len() + 24)
            || !key.starts_with(&key_prefix)
    }) {
        return Err(corrupt());
    }
    let upgrades = super::super::super::super::super::upgraded_prefix(
        original.volume_id,
        original.volume_generation,
    );
    if !read_page(tr, &upgrades, None, 1, false)
        .await?
        .items
        .is_empty()
    {
        return Err(corrupt());
    }
    let page = read_page(tr, &key_prefix, after, 8, false).await?;
    let counts = futures_util::future::try_join_all(page.items.iter().map(|(key, raw)| async {
        if !reverse && key.len() == key_prefix.len() + 16 {
            let pending =
                super::super::super::super::shared_records::DeferredSharedReservation::decode(raw)?;
            let first = pending.plan().members()[0].intent();
            if pending.plan().group().as_bytes() != &key[key_prefix.len()..]
                || first.volume_generation != original.volume_generation
                || first.volume_id != original.volume_id
                || pending.plan().index() != expected.base
            {
                return Err(corrupt());
            }
            let point = load_point(tr, first).await?.ok_or_else(corrupt)?;
            if point.session != expected.session {
                return Err(corrupt());
            }
            let group = group_head_at(tr, original, head, point.ordinal).await?;
            let seed = load_seed(tr, original, &group).await?;
            require_shared_seed(&seed, &group, &pending)?;
            if seed.scope != expected.scope {
                return Err(corrupt());
            }
            for member in pending.plan().members() {
                require_claims_at(tr, member.intent()).await?;
            }
            return Ok(pending.plan().members().len() as u64);
        }
        if key.len() != key_prefix.len() + 24 {
            return Err(corrupt());
        }
        let tail = &key[key_prefix.len()..];
        let epoch = u64::from_be_bytes(tail[..8].try_into().map_err(|_| corrupt())?);
        let operation = Uuid::from_slice(&tail[8..]).map_err(|_| corrupt())?;
        if reverse {
            if raw.as_slice() != original.namespace.as_bytes() {
                return Err(corrupt());
            }
            let key = point_key(
                original,
                &Member {
                    epoch,
                    operation,
                    admission: [0; 32],
                },
            );
            let point: MemberPoint =
                decode(&key, &tr.get(&key, false).await?.ok_or_else(corrupt)?)?;
            if point.session != expected.session {
                return Err(corrupt());
            }
            let group = group_head_at(tr, original, head, point.ordinal).await?;
            let seed = load_seed(tr, original, &group).await?;
            if seed.shared {
                let pending = super::super::super::super::shared_records::load_paged_shared_at(
                    tr, original, seed.batch, false,
                )
                .await?;
                require_shared_seed(&seed, &group, &pending)?;
                let member = pending
                    .plan()
                    .members()
                    .get(point.position as usize)
                    .ok_or_else(corrupt)?
                    .intent();
                if seed.scope != expected.scope
                    || point.seed != group.seed
                    || point.admission != pending.fingerprint()
                    || member.operation_id != operation
                    || member.request_epoch != epoch
                    || member.volume_id != original.volume_id
                    || member.volume_generation != original.volume_generation
                {
                    return Err(corrupt());
                }
                require_claims_at(tr, member).await?;
                return Ok(1u64);
            }
        }
        let admission = if reverse {
            if raw.as_slice() != original.namespace.as_bytes() {
                return Err(corrupt());
            }
            let admission_key = [volume_prefix(original).as_slice(), tail].concat();
            let admission_raw = tr.get(&admission_key, false).await?.ok_or_else(corrupt)?;
            BodyAppendAdmission::decode(&admission_raw, original.namespace, epoch, operation)?
        } else {
            BodyAppendAdmission::decode(raw, original.namespace, epoch, operation)?
        };
        let member = &admission.original;
        if member.volume_id != original.volume_id
            || member.volume_generation != original.volume_generation
            || admission.index != expected.base
            || scope_for(&admission) != expected.scope
            || !admission.paged_visibility
        {
            return Err(corrupt());
        }
        let point = load_point(tr, member).await?.ok_or_else(corrupt)?;
        if point.session != expected.session {
            return Err(corrupt());
        }
        let group = group_head_at(tr, original, head, point.ordinal).await?;
        let seed = load_seed(tr, original, &group).await?;
        if point.seed != group.seed
            || point.admission != digest(&admission.encode())
            || seed
                .members
                .get(point.position as usize)
                .is_none_or(|saved| {
                    saved.epoch != epoch
                        || saved.operation != operation
                        || saved.admission != point.admission
                })
        {
            return Err(corrupt());
        }
        require_claims_at(tr, member).await?;
        Ok(1u64)
    }))
    .await?;
    let count = counts
        .into_iter()
        .try_fold(0u64, |sum, n| sum.checked_add(n).ok_or_else(corrupt))?;
    Ok((page.next, count))
}

#[cfg(test)]
mod growing_membership_tests {
    use super::*;

    #[test]
    fn published_prefix_high_ordinal_keeps_membership_metadata_bounded() {
        let ordinal = (1u64 << 40) + 257;
        let count = ordinal + 1;
        let len = (u64::BITS - count.leading_zeros()) as usize;
        let peaks = (0..len)
            .map(|height| {
                if count & (1u64 << height) == 0 {
                    [0; 32]
                } else {
                    [height as u8 + 1; 32]
                }
            })
            .collect::<Vec<_>>();
        let head = Head {
            session: Uuid::from_u128(1),
            ordinal,
            seed: [1; 32],
            phase: Phase::Published {
                body: [2; 32],
                marker: [3; 32],
                prefix: [4; 32],
                source: [5; 32],
            },
            peaks,
        };
        assert_eq!(published_count(&head).unwrap(), count);
        assert!(require_peaks(&head).is_ok());
        assert_ne!(membership_root(&head).unwrap(), [0; 32]);
        assert!(encode(b"head-budget", &head).unwrap().len() <= MAX_RECORD + 32);
    }
    #[test]
    fn per_group_budget_does_not_cap_prefix_capacity() {
        let mut seed = OriginalGroup {
            shared: false,
            prior_shared: false,
            session: Uuid::from_u128(1),
            ordinal: 1024,
            batch: Uuid::from_u128(2),
            predecessor: [1; 32],
            predecessor_source: [2; 32],
            scope: [3; 32],
            start: 512,
            end: 528,
            bytes: 8 << 20,
            prior_files: 1 << 40,
            prior_bytes: (64u64 << 30) + 17,
            members: vec![Member {
                epoch: 1,
                operation: Uuid::from_u128(3),
                admission: [4; 32],
            }],
        };
        assert_eq!(
            seed.totals().unwrap(),
            ((1u64 << 40) + 1, (64u64 << 30) + 17 + (8 << 20))
        );
        seed.prior_bytes = u64::MAX;
        assert!(seed.totals().is_err());
    }
}
