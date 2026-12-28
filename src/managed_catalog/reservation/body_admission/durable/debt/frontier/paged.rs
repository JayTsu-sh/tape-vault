//! Point-addressed original group phases. The original manifest, Q records and
//! typed marker remain authoritative; this head does not grant device WRITE.
use super::*;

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
    session: Uuid,
    ordinal: u64,
    batch: Uuid,
    predecessor: [u8; 32],
    predecessor_source: [u8; 32],
    scope: [u8; 32],
    start: u64,
    end: u64,
    bytes: u64,
    members: Vec<Member>,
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
        session,
        ordinal,
        batch: first.batch,
        predecessor,
        predecessor_source,
        scope,
        start: first.start_block,
        end: admissions.last().unwrap().end_block,
        bytes,
        members,
    })
}
async fn load_head(tr: &Transaction, original: &ActiveFileIntent) -> Result<Option<Head>> {
    let key = head_key(original);
    tr.get(&key, false)
        .await?
        .map(|raw| decode(&key, &raw))
        .transpose()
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
        return Ok(());
    }
    let seed = new_seed(admissions, first.batch, 0, [0; 32], [0; 32])?;
    install_seed(tr, original, seed).await
}

async fn install_seed(
    tr: &Transaction,
    original: &ActiveFileIntent,
    seed: OriginalGroup,
) -> Result<()> {
    let mut head = Head {
        session: seed.session,
        ordinal: seed.ordinal,
        seed: [0; 32],
        phase: Phase::Reserved,
    };
    let seed_key = phase_key(original, &head, b'r');
    let seed_value = encode(&seed_key, &seed)?;
    head.seed = digest(&seed_value);
    let mut rows = vec![(seed_key, seed_value)];
    for (position, member) in seed.members.iter().enumerate() {
        let key = point_key(original, member);
        rows.push((key.clone(), encode(&key, &point(&head, position, member))?));
    }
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
    let hkey = head_key(original);
    let hvalue = encode(&hkey, &head)?;
    Ok(vec![(key, value), (hkey, hvalue)])
}
pub(in crate::managed_catalog::reservation::body_admission) async fn require_registered_at(
    tr: &Transaction,
    members: &[(&DurableBodyEvidence, &IndexDebt)],
) -> Result<()> {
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
    let seed = load_seed(tr, next, &head).await?;
    let admission = read_admission(tr, next, &seed.members[0]).await?;
    let leader = &admission.original;
    if leader.owner_epoch != epoch
        || admission.route != route
        || admission.reservation != reservation
        || leader.volume_scan_id != next.volume_scan_id
        || leader.volume_generation != next.volume_generation
        || leader.pool_id != next.pool_id
        || leader.library_serial != next.library_serial
    {
        return Err(CatalogError::OwnerFenced);
    }
    checkpoint::require_no_unregistered_checkpoint_at(tr, leader).await?;
    volume_write_binding::require_execution_at(tr, namespace, next.volume_id, epoch).await?;
    ManagedCatalog::verify_reserved_append_tail_at(
        tr,
        &leader.library_serial,
        route,
        epoch,
        admission.index,
        seed.start,
    )
    .await?;
    let members = load_ordered_group(tr, leader).await?.ok_or_else(corrupt)?;
    let refs = members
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
        )?
    {
        return Err(corrupt());
    }
    for (member, expected) in seed.members.iter().zip(&admissions) {
        let admission = read_admission(tr, next, member).await?;
        let original = &admission.original;
        if admission.encode() != expected.encode()
            || tr
                .get(
                    &super::super::super::super::super::volume_key(original),
                    false,
                )
                .await?
                .as_deref()
                != Some(original.namespace.as_bytes())
            || tr
                .get(
                    &super::super::super::super::super::upgraded_key(original),
                    false,
                )
                .await?
                .is_some()
            || !claims_match(tr, original).await?
            || matching_at(tr, &receipt_stub(original))
                .await?
                .is_none_or(|(saved, _)| saved != *original)
        {
            return Err(corrupt());
        }
    }
    let marker = directory_overlay::require_frontier_marker_at(tr, leader, &members).await?;
    require_publication(tr, leader, &head, &seed, &refs, &marker).await?;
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
    let group = Group::capture(&refs)?;
    let Phase::Published { prefix, .. } = head.phase else {
        return Err(corrupt());
    };
    Ok(Some(PagedAppendPredecessor {
        files: seed.members.len() as u64,
        bytes: seed.bytes,
        end_block: seed.end,
        base: admission.index,
        source_proof: group.proof,
        after_view: group.after,
        after_uid: group.after_uid,
        prefix,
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

#[cfg(test)]
impl ManagedCatalog {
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
pub(in crate::managed_catalog::reservation::body_admission) struct PagedPrefixProof {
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
    };
    let key = phase_key(original, &head, b'r');
    let raw = tr.get(&key, false).await?.ok_or_else(corrupt)?;
    head.seed = digest(&raw);
    let key = phase_key(original, &head, b'p');
    head.phase = decode(&key, &tr.get(&key, false).await?.ok_or_else(corrupt)?)?;
    if !matches!(head.phase, Phase::Published { .. }) {
        return Err(corrupt());
    }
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
    // The first two-group tracer proves the predecessor link directly. Long
    // prefixes need a paged authenticated membership path before activation.
    if point.ordinal != latest.ordinal {
        let tail_seed = load_seed(tr, original, &latest).await?;
        let Phase::Published { prefix, source, .. } = head.phase else {
            return Err(corrupt());
        };
        if latest.ordinal != point.ordinal + 1
            || tail_seed.predecessor != prefix
            || tail_seed.predecessor_source != source
        {
            return Err(corrupt());
        }
    }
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
        )?
    {
        return Err(corrupt());
    }
    Ok(members)
}

async fn prefix_with_head(
    tr: &Transaction,
    original: &ActiveFileIntent,
    latest: &Head,
    historical: bool,
) -> Result<(Vec<(DurableBodyEvidence, IndexDebt)>, PagedPrefixProof)> {
    let Phase::Published { prefix, source, .. } = latest.phase else {
        return Err(CatalogError::PoolBusy);
    };
    // Controlled exact checkpoint prefix. No production auto-selection while
    // the unbounded paged retirement protocol is unavailable.
    if latest.ordinal > 1 {
        return Err(CatalogError::PoolBusy);
    }
    let mut members = Vec::new();
    let mut groups = Vec::new();
    let mut previous = ([0; 32], [0; 32]);
    for ordinal in 0..=latest.ordinal {
        let head = group_head_at(tr, original, latest, ordinal).await?;
        let seed = load_seed(tr, original, &head).await?;
        if (seed.predecessor, seed.predecessor_source) != previous {
            return Err(corrupt());
        }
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
        let Phase::Published { prefix, source, .. } = head.phase else {
            return Err(corrupt());
        };
        previous = (prefix, source);
        groups.push(Group::capture(&refs)?);
        members.extend(this);
    }
    require_paged_chain(&groups)?;
    if previous != (prefix, source) {
        return Err(corrupt());
    }
    let first = &members[0].0.admission;
    let last = groups.last().ok_or_else(corrupt)?;
    let bytes = groups
        .iter()
        .try_fold(0u64, |total, group| total.checked_add(group.bytes))
        .ok_or_else(corrupt)?;
    let proof = PagedPrefixProof {
        first_leader: first.original.clone(),
        group_count: groups.len() as u64,
        files: groups.iter().map(|group| group.files as u64).sum(),
        bytes,
        source_proof: source,
        prefix,
        base: first.index,
        end: last.end,
        after: last.after,
        after_uid: last.after_uid,
    };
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
    let member = Member {
        epoch: original.request_epoch,
        operation: original.operation_id,
        admission: digest(&first_leader.encode()),
    };
    let (point, active) =
        futures_util::try_join!(load_point(tr, original), load_head(tr, original))?;
    let point = point.ok_or_else(corrupt)?;
    if !first_leader.paged_visibility
        || point.ordinal != 0
        || point.position != 0
        || point.admission != member.admission
        || active.is_some_and(|head| head.session == point.session)
    {
        return Err(corrupt());
    }
    let archive = archive_key(original, point.session);
    let head: Head = decode(
        &archive,
        &tr.get(&archive, false).await?.ok_or_else(corrupt)?,
    )?;
    let Phase::Published { prefix, source, .. } = head.phase else {
        return Err(corrupt());
    };
    if head.session != point.session
        || head.ordinal.checked_add(1) != Some(groups)
        || !(1..=2).contains(&groups)
        || source != expected_source
        || expected_prefix.is_some_and(|expected| expected != prefix)
    {
        return Err(corrupt());
    }
    let mut first = Head {
        session: point.session,
        ordinal: 0,
        seed: point.seed,
        phase: Phase::Reserved,
    };
    let first_key = phase_key(original, &first, b'r');
    let final_key = phase_key(original, &head, b'p');
    let final_seed_key = phase_key(original, &head, b'r');
    let (first_raw, final_phase, final_seed_raw) = futures_util::try_join!(
        tr.get(&first_key, false),
        tr.get(&final_key, false),
        tr.get(&final_seed_key, false)
    )?;
    let first_raw = first_raw.ok_or_else(corrupt)?;
    let seed: OriginalGroup = decode(&first_key, &first_raw)?;
    if digest(&first_raw) != point.seed
        || seed.session != point.session
        || seed.ordinal != 0
        || seed.batch != first_leader.batch
        || seed.scope != scope_for(first_leader)
        || seed.start != first_leader.start_block
        || seed.predecessor != [0; 32]
        || seed.predecessor_source != [0; 32]
        || seed.members.first() != Some(&member)
        || final_phase.as_deref() != Some(encode(&final_key, &head.phase)?.as_slice())
    {
        return Err(corrupt());
    }
    let final_seed_raw = final_seed_raw.ok_or_else(corrupt)?;
    let final_seed: OriginalGroup = decode(&final_seed_key, &final_seed_raw)?;
    if digest(&final_seed_raw) != head.seed
        || final_seed.session != head.session
        || final_seed.ordinal != head.ordinal
    {
        return Err(corrupt());
    }
    let last_group = archived_group_phase_at(tr, original, &head, &final_seed).await?;
    if groups == 2 {
        let first_phase_key = phase_key(original, &first, b'p');
        let first_phase: Phase = decode(
            &first_phase_key,
            &tr.get(&first_phase_key, false).await?.ok_or_else(corrupt)?,
        )?;
        let Phase::Published { prefix, source, .. } = first_phase else {
            return Err(corrupt());
        };
        if final_seed.predecessor != prefix || final_seed.predecessor_source != source {
            return Err(corrupt());
        }
        first.phase = first_phase;
        let first_group = archived_group_phase_at(tr, original, &first, &seed).await?;
        require_paged_chain(&[first_group, last_group])?;
    } else {
        require_paged_chain(&[last_group])?;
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
    let (members, proof) = load_published_prefix_at(tr, &prior.leader).await?;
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
        members[0].0.admission.start_block,
    )
    .await?;
    if proof.group_count != 1
        || prior.leader != proof.first_leader
        || prior.base != committed(proof.base)
        || prior.end != proof.end
        || prior.source != proof.source_proof
        || prior.after != proof.after
        || prior.reservation != first.reservation
        || first.start_block != proof.end
        || first.index != proof.base
    {
        return Err(CatalogError::PoolBusy);
    }
    let head = load_head(tr, &prior.leader).await?.ok_or_else(corrupt)?;
    let prior_seed = load_seed(tr, &prior.leader, &head).await?;
    let seed = new_seed(
        admissions,
        head.session,
        1,
        proof.prefix,
        proof.source_proof,
    )?;
    if seed.scope != prior_seed.scope || seed.batch == prior_seed.batch {
        return Err(corrupt());
    }
    install_seed(tr, &first.original, seed).await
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
    if head.ordinal > 0 && !matches!(head.phase, Phase::Published { .. }) {
        return Err(CatalogError::PoolBusy);
    }
    let first = group_head_at(tr, original, &head, 0).await?;
    let seed = load_seed(tr, original, &first).await?;
    let leader = read_admission(tr, original, &seed.members[0])
        .await?
        .original;
    live_group_at(tr, &leader).await?;
    Ok(leader)
}

pub(in crate::managed_catalog::reservation::body_admission) async fn occupied_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
) -> Result<u64> {
    let head = load_head(tr, original).await?.ok_or_else(corrupt)?;
    if head.ordinal > 1 {
        return Err(CatalogError::PoolBusy);
    }
    let mut count = 0u64;
    for ordinal in 0..=head.ordinal {
        let group = group_head_at(tr, original, &head, ordinal).await?;
        let seed = load_seed(tr, original, &group).await?;
        let leader = read_admission(tr, original, &seed.members[0])
            .await?
            .original;
        let live = live_group_at(tr, &leader).await?;
        count = count.checked_add(live.len() as u64).ok_or_else(corrupt)?;
    }
    Ok(count)
}
