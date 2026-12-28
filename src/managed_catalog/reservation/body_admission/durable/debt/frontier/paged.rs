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
    {
        return Err(corrupt());
    }
    // Bounded members of this group; operation keys cannot alias another group.
    for (position, member) in seed.members.iter().enumerate() {
        let key = point_key(original, member);
        if tr.get(&key, false).await?.as_deref()
            != Some(encode(&key, &point(head, position, member))?.as_slice())
        {
            return Err(corrupt());
        }
    }
    Ok(seed)
}
async fn current(
    tr: &Transaction,
    admissions: &[&BodyAppendAdmission],
) -> Result<(Head, OriginalGroup)> {
    let first = admissions.first().ok_or_else(corrupt)?;
    let head = load_head(tr, &first.original).await?.ok_or_else(corrupt)?;
    let seed = load_seed(tr, &first.original, &head).await?;
    if seed != new_seed(admissions, head.session, head.ordinal, seed.predecessor)? {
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
    let seed = new_seed(admissions, first.batch, 0, [0; 32])?;
    let mut head = Head {
        session: seed.session,
        ordinal: 0,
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
fn published_phase(seed: &OriginalGroup, head: &Head, body: [u8; 32], marker: &[u8]) -> Phase {
    let marker = digest(marker);
    let prefix = Sha256::new()
        .chain_update(b"tape-rs/paged-append-prefix/1")
        .chain_update(seed.predecessor)
        .chain_update(head.seed)
        .chain_update(body)
        .chain_update(marker)
        .finalize()
        .into();
    Phase::Published {
        body,
        marker,
        prefix,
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
    head.phase = published_phase(&seed, &head, body, marker);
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
    let phase = published_phase(seed, head, body, marker);
    let key = phase_key(original, head, b'p');
    if head.phase != phase
        || tr.get(&key, false).await?.as_deref() != Some(encode(&key, &phase)?.as_slice())
    {
        return Err(corrupt());
    }
    Ok(())
}

pub(in crate::managed_catalog::reservation::body_admission) async fn require_published_at(
    tr: &Transaction,
    members: &[(&DurableBodyEvidence, &IndexDebt)],
    marker: &[u8],
) -> Result<()> {
    let admissions = members
        .iter()
        .map(|(proof, _)| &proof.admission)
        .collect::<Vec<_>>();
    let leader = &admissions[0].original;
    let (head, seed) = current(tr, &admissions).await?;
    require_publication(tr, leader, &head, &seed, members, marker).await
}

/// Only the verified physical settlement transaction may clear this head.
/// Longer chains will require a sealed checkpoint prefix before retirement.
pub(in crate::managed_catalog::reservation::body_admission) async fn retire_at(
    tr: &Transaction,
    members: &[(&DurableBodyEvidence, &IndexDebt)],
    marker: &[u8],
) -> Result<()> {
    let admissions = members
        .iter()
        .map(|(proof, _)| &proof.admission)
        .collect::<Vec<_>>();
    let leader = &admissions[0].original;
    let (head, seed) = current(tr, &admissions).await?;
    if head.ordinal != 0 {
        return Err(corrupt());
    }
    require_publication(tr, leader, &head, &seed, members, marker).await?;
    tr.clear(&head_key(leader));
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
    if seed != new_seed(&admissions, head.session, head.ordinal, seed.predecessor)? {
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
