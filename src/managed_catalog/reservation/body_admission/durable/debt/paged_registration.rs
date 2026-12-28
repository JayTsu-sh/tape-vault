//! Immutable prepared members and the original successful body barrier.
//! This is an experimental extension of v4 admission. A v5 seal can only
//! be reconstructed after observing the original barrier in FDB.
use super::*;

const SUBTYPE: u8 = 23;
const PLAN_DOMAIN: &[u8] = b"tape-rs/paged-body-registration/1";
const BARRIER_DOMAIN: &[u8] = b"tape-rs/paged-body-barrier/1";
const PAGE_BYTES: usize = 64 * 1024;
const MAX_MEMBER_BYTES: usize = (1 << 20) + 2 * PAGE_BYTES;
#[cfg(test)]
const MAX_MEMBER_PAGES: usize = MAX_MEMBER_BYTES.div_ceil(PAGE_BYTES);
const MANIFEST_BYTES: usize = 99;
const DESCRIPTOR_BYTES: usize = 36;
const MAX_PLAN_BYTES: usize = 6 << 20;

fn guard_key(leader: &ActiveFileIntent) -> Vec<u8> {
    let mut key = group_key(leader);
    key.push(b'r');
    key
}

fn barrier_key(leader: &ActiveFileIntent) -> Vec<u8> {
    super::super::record_key_for(leader, SUBTYPE)
}

#[cfg(test)]
fn stage_prefix(leader: &ActiveFileIntent) -> Vec<u8> {
    let mut key = barrier_key(leader);
    key.push(b'p');
    key
}

#[cfg(test)]
fn member_prefix(leader: &ActiveFileIntent, ordinal: usize) -> Vec<u8> {
    let mut key = stage_prefix(leader);
    key.extend_from_slice(&(ordinal as u16).to_be_bytes());
    key
}

#[cfg(test)]
fn member_page_key(prefix: &[u8], page: usize) -> Vec<u8> {
    let mut key = prefix.to_vec();
    key.extend_from_slice(&(page as u16).to_be_bytes());
    key
}

#[cfg(test)]
fn member_seal_key(leader: &ActiveFileIntent, ordinal: usize) -> Vec<u8> {
    let mut key = stage_prefix(leader);
    key.extend_from_slice(&u16::MAX.to_be_bytes());
    key.extend_from_slice(&(ordinal as u16).to_be_bytes());
    key
}

fn sealed(domain: &[u8], key: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut raw = Sha256::new()
        .chain_update(domain)
        .chain_update(key)
        .chain_update(payload)
        .finalize()
        .to_vec();
    raw.extend_from_slice(payload);
    raw
}

#[cfg(test)]
#[derive(Clone)]
struct MemberDescriptor {
    bytes: usize,
    seal: [u8; 32],
}

#[cfg(test)]
impl MemberDescriptor {
    fn new(bytes: &[u8]) -> Result<Self> {
        if bytes.is_empty() || bytes.len() > MAX_MEMBER_BYTES {
            return Err(CatalogError::Invalid("分页正文原成员元数据超出预算"));
        }
        Ok(Self {
            bytes: bytes.len(),
            seal: Sha256::digest(bytes).into(),
        })
    }

    fn require(&self, bytes: &[u8]) -> Result<()> {
        if bytes.len() != self.bytes || Sha256::digest(bytes)[..] != self.seal {
            return Err(CatalogError::Corrupt("分页正文原成员暂存内容不同"));
        }
        Ok(())
    }
}

struct Plan {
    #[cfg(test)]
    raw: Vec<u8>,
    manifest: Vec<u8>,
    #[cfg(test)]
    members: Vec<MemberDescriptor>,
}

impl Plan {
    #[cfg(test)]
    fn new(leader: &ActiveFileIntent, manifest: &[u8], payloads: &[Vec<u8>]) -> Result<Self> {
        let mut payload = vec![1];
        payload.extend_from_slice(manifest);
        for bytes in payloads {
            let member = MemberDescriptor::new(bytes)?;
            payload.extend_from_slice(&(member.bytes as u32).to_be_bytes());
            payload.extend_from_slice(&member.seal);
        }
        let raw = sealed(PLAN_DOMAIN, &guard_key(leader), &payload);
        Self::decode(leader, &raw)
    }

    fn decode(leader: &ActiveFileIntent, raw: &[u8]) -> Result<Self> {
        let invalid = || CatalogError::Corrupt("分页正文原登记计划无效");
        let header = 33 + MANIFEST_BYTES;
        if raw.len() < header
            || raw.len() > header + super::super::super::MAX_PAGED_GROUP_FILES * DESCRIPTOR_BYTES
            || (raw.len() - header) % DESCRIPTOR_BYTES != 0
            || raw[32] != 1
            || raw != sealed(PLAN_DOMAIN, &guard_key(leader), &raw[32..])
        {
            return Err(invalid());
        }
        let manifest = raw[33..header].to_vec();
        let count =
            u16::from_be_bytes(manifest[33..35].try_into().expect("fixed manifest")) as usize;
        if manifest[32] != PAGED_REGISTRATION_MANIFEST
            || count == 0
            || count != (raw.len() - header) / DESCRIPTOR_BYTES
        {
            return Err(invalid());
        }
        let mut total = 0usize;
        #[cfg(test)]
        let mut members = Vec::with_capacity(count);
        for member in raw[header..].chunks_exact(DESCRIPTOR_BYTES) {
            let bytes = u32::from_be_bytes(member[..4].try_into().expect("fixed length")) as usize;
            if !(1..=MAX_MEMBER_BYTES).contains(&bytes) {
                return Err(invalid());
            }
            total = total.checked_add(bytes).ok_or_else(invalid)?;
            #[cfg(test)]
            members.push(MemberDescriptor {
                bytes,
                seal: member[4..].try_into().expect("fixed seal"),
            });
        }
        if total > MAX_PLAN_BYTES {
            return Err(invalid());
        }
        Ok(Self {
            #[cfg(test)]
            raw: raw.to_vec(),
            manifest,
            #[cfg(test)]
            members,
        })
    }

    #[cfg(test)]
    fn barrier(&self, leader: &ActiveFileIntent) -> Vec<u8> {
        sealed(BARRIER_DOMAIN, &barrier_key(leader), &self.raw)
    }

    #[cfg(test)]
    async fn require_barrier_at(&self, tr: &Transaction, leader: &ActiveFileIntent) -> Result<()> {
        if tr.get(&barrier_key(leader), false).await?.as_deref()
            != Some(self.barrier(leader).as_slice())
        {
            return Err(CatalogError::Incomplete);
        }
        Ok(())
    }

    #[cfg(test)]
    async fn require_guard_at(&self, tr: &Transaction, leader: &ActiveFileIntent) -> Result<()> {
        if tr.get(&guard_key(leader), false).await?.as_deref() != Some(self.raw.as_slice()) {
            return Err(CatalogError::Corrupt("分页正文原登记计划不同"));
        }
        Ok(())
    }

    #[cfg(test)]
    async fn require_pages_at(
        &self,
        tr: &Transaction,
        leader: &ActiveFileIntent,
        pages: &paged_manifest::Rows,
    ) -> Result<()> {
        let mut expected = pages.clone();
        expected.push((guard_key(leader), self.raw.clone()));
        let rows = read_page(tr, &group_key(leader), None, expected.len() + 1, false).await?;
        if rows.next.is_some() || rows.items != expected {
            return Err(CatalogError::Corrupt("分页正文原登记成员清单不同"));
        }
        Ok(())
    }
}

#[cfg(test)]
struct Member {
    evidence: DurableBodyEvidence,
    debt: IndexDebt,
    digests: Vec<[u8; 32]>,
    segment_seal: Option<[u8; 32]>,
}

#[cfg(test)]
impl Member {
    fn encode(member: &PreparedDeferredMember) -> Result<Vec<u8>> {
        let proof = member.evidence.encode();
        let debt = member.debt.encode(&member.evidence)?;
        let mut raw = Vec::new();
        raw.extend_from_slice(&(proof.len() as u32).to_be_bytes());
        raw.extend_from_slice(&(debt.len() as u32).to_be_bytes());
        raw.push(u8::from(member.digests.segment_seal.is_some()));
        raw.extend_from_slice(&member.digests.segment_seal.unwrap_or([0; 32]));
        raw.extend_from_slice(&proof);
        raw.extend_from_slice(&debt);
        raw.extend_from_slice(member.digests.hashes().as_flattened());
        MemberDescriptor::new(&raw)?;
        Ok(raw)
    }

    fn decode(admission: &BodyAppendAdmission, raw: &[u8]) -> Result<Self> {
        let invalid = || CatalogError::Corrupt("分页正文原成员元数据无效");
        const HEADER: usize = 41;
        if raw.len() < HEADER || raw.len() > MAX_MEMBER_BYTES {
            return Err(invalid());
        }
        let proof_len = u32::from_be_bytes(raw[..4].try_into().expect("fixed length")) as usize;
        let debt_len = u32::from_be_bytes(raw[4..8].try_into().expect("fixed length")) as usize;
        let proof_end = HEADER.checked_add(proof_len).ok_or_else(invalid)?;
        let debt_end = proof_end
            .checked_add(debt_len)
            .filter(|end| *end <= raw.len())
            .ok_or_else(invalid)?;
        let segment_seal = match raw[8] {
            0 if raw[9..HEADER] == [0; 32] => None,
            1 => Some(raw[9..HEADER].try_into().expect("fixed segment seal")),
            _ => return Err(invalid()),
        };
        let evidence = DurableBodyEvidence::decode(&admission.original, &raw[HEADER..proof_end])?;
        if evidence.admission.encode() != admission.encode() {
            return Err(invalid());
        }
        let debt = IndexDebt::decode(&evidence, &raw[proof_end..debt_end])?;
        if !(raw.len() - debt_end).is_multiple_of(32) {
            return Err(invalid());
        }
        let digests = raw[debt_end..]
            .chunks_exact(32)
            .map(|digest| digest.try_into().expect("fixed digest"))
            .collect::<Vec<_>>();
        debt.require_digest_root(&evidence, &digests)?;
        Ok(Self {
            evidence,
            debt,
            digests,
            segment_seal,
        })
    }

    async fn load_at(
        tr: &Transaction,
        plan: &Plan,
        leader: &ActiveFileIntent,
        ordinal: usize,
        admission: &BodyAppendAdmission,
    ) -> Result<Self> {
        let descriptor = &plan.members[ordinal];
        let prefix = member_prefix(leader, ordinal);
        let count = descriptor.bytes.div_ceil(PAGE_BYTES);
        let rows = read_page(tr, &prefix, None, MAX_MEMBER_PAGES + 1, false).await?;
        if rows.next.is_some()
            || rows.items.len() != count
            || tr
                .get(&member_seal_key(leader, ordinal), false)
                .await?
                .as_deref()
                != Some(descriptor.seal.as_slice())
        {
            return Err(CatalogError::Corrupt("分页正文原成员暂存页缺失"));
        }
        let mut raw = Vec::with_capacity(descriptor.bytes);
        for (page, (key, value)) in rows.items.into_iter().enumerate() {
            if key != member_page_key(&prefix, page)
                || value.len() != (descriptor.bytes - page * PAGE_BYTES).min(PAGE_BYTES)
            {
                return Err(CatalogError::Corrupt("分页正文原成员暂存页错序"));
            }
            raw.extend_from_slice(&value);
        }
        descriptor.require(&raw)?;
        Self::decode(admission, &raw)
    }
}

pub(in super::super) async fn has_guard_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
) -> Result<bool> {
    Ok(tr.get(&guard_key(leader), false).await?.is_some())
}

pub(super) async fn require_sealed_barrier_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    manifest: &[u8],
) -> Result<()> {
    let raw = tr
        .get(&barrier_key(leader), false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if raw.len() < 32 || raw.as_ref() != sealed(BARRIER_DOMAIN, &barrier_key(leader), &raw[32..]) {
        return Err(CatalogError::Corrupt("分页正文原屏障观察记录无效"));
    }
    let plan = Plan::decode(leader, &raw[32..])?;
    if plan.manifest != manifest || has_guard_at(tr, leader).await? {
        return Err(CatalogError::Corrupt("分页正文原屏障与封存清单不同"));
    }
    Ok(())
}

#[cfg(test)]
fn set_retry_budget(tr: &Transaction) -> std::result::Result<(), foundationdb::FdbError> {
    use foundationdb::options::TransactionOption;
    tr.set_option(TransactionOption::Timeout(4000))?;
    tr.set_option(TransactionOption::RetryLimit(3))?;
    Ok(())
}

#[cfg(test)]
pub(super) async fn stage(
    catalog: &ManagedCatalog,
    members: &[PreparedDeferredMember],
    manifest: &[u8],
    pages: &paged_manifest::Rows,
) -> Result<Vec<u8>> {
    let first = &members.first().ok_or(CatalogError::Incomplete)?.evidence;
    if !first.admission.paged_registration {
        return Err(CatalogError::Invalid("分页正文原登记准入版本不同"));
    }
    let leader = &first.admission.original;
    let admissions = members
        .iter()
        .map(|member| &member.evidence.admission)
        .collect::<Vec<_>>();
    let payloads = members
        .iter()
        .map(Member::encode)
        .collect::<Result<Vec<_>>>()?;
    let plan = Plan::new(leader, manifest, &payloads)?;
    let plan = &plan;
    let admissions = &admissions;
    catalog
        .db
        .run(|tr, _| async move {
            set_retry_budget(&tr)?;
            let result = async {
                super::super::super::require_exact_group_at(&tr, admissions).await?;
                first.require_registration_at(&tr).await?;
                if tr.get(&barrier_key(leader), false).await?.is_some() {
                    return Err(CatalogError::Incomplete);
                }
                if has_guard_at(&tr, leader).await? {
                    plan.require_pages_at(&tr, leader, pages).await?;
                } else {
                    if paged_manifest::require_staged_prefix_at(&tr, &group_key(leader), pages)
                        .await?
                        != pages.len()
                    {
                        return Err(CatalogError::Incomplete);
                    }
                    tr.set(&guard_key(leader), &plan.raw);
                }
                Ok(())
            }
            .await;
            requests::retry_result(result)
        })
        .await??;
    for (ordinal, (member, raw)) in members.iter().zip(&payloads).enumerate() {
        let evidence = &member.evidence;
        let descriptor = &plan.members[ordinal];
        let prefix = member_prefix(leader, ordinal);
        let rows = raw
            .chunks(PAGE_BYTES)
            .enumerate()
            .map(|(page, bytes)| (member_page_key(&prefix, page), bytes.to_vec()))
            .collect::<Vec<_>>();
        let prefix = &prefix;
        let rows = &rows;
        catalog
            .db
            .run(|tr, _| async move {
                set_retry_budget(&tr)?;
                let result = async {
                    super::super::super::require_exact_group_at(&tr, admissions).await?;
                    evidence.require_registration_at(&tr).await?;
                    plan.require_guard_at(&tr, leader).await?;
                    if tr.get(&barrier_key(leader), false).await?.is_some() {
                        return Err(CatalogError::Incomplete);
                    }
                    let saved = read_page(&tr, prefix, None, MAX_MEMBER_PAGES + 1, false).await?;
                    let seal_key = member_seal_key(leader, ordinal);
                    let seal = tr.get(&seal_key, false).await?;
                    if saved.next.is_some() {
                        return Err(CatalogError::Corrupt("分页正文原成员暂存页不同"));
                    }
                    if saved.items.is_empty() && seal.is_none() {
                        for (key, value) in rows.iter() {
                            tr.set(key, value);
                        }
                        tr.set(&seal_key, &descriptor.seal);
                    } else if saved.items != *rows
                        || seal.as_deref() != Some(descriptor.seal.as_slice())
                    {
                        // Every member page and its seal share one original
                        // transaction. A partial saved member is corruption.
                        return Err(CatalogError::Corrupt("分页正文原成员暂存页不同"));
                    }
                    Ok(())
                }
                .await;
                requests::retry_result(result)
            })
            .await??;
    }
    Ok(plan.raw.clone())
}

/// Only called immediately following successful original physical persistence.
/// A retry can persist the exact same observation, but cannot issue a CDB.
#[cfg(test)]
pub(super) async fn observe_barrier(
    catalog: &ManagedCatalog,
    members: &[PreparedDeferredMember],
    pages: &paged_manifest::Rows,
    original_plan: &[u8],
) -> Result<()> {
    let first = &members.first().ok_or(CatalogError::Incomplete)?.evidence;
    if !first.admission.paged_registration {
        return Err(CatalogError::Invalid("分页正文原登记准入版本不同"));
    }
    let leader = &first.admission.original;
    let admissions = members
        .iter()
        .map(|member| &member.evidence.admission)
        .collect::<Vec<_>>();
    let admissions = &admissions;
    catalog
        .db
        .run(|tr, _| async move {
            set_retry_budget(&tr)?;
            let result = async {
                super::super::super::require_exact_group_at(&tr, admissions).await?;
                first.require_registration_at(&tr).await?;
                let plan = Plan::decode(leader, original_plan)?;
                plan.require_guard_at(&tr, leader).await?;
                plan.require_pages_at(&tr, leader, pages).await?;
                if plan.members.len() != members.len() {
                    return Err(CatalogError::Corrupt("分页正文原屏障成员数不同"));
                }
                for (ordinal, descriptor) in plan.members.iter().enumerate() {
                    if tr
                        .get(&member_seal_key(leader, ordinal), false)
                        .await?
                        .as_deref()
                        != Some(descriptor.seal.as_slice())
                    {
                        return Err(CatalogError::Incomplete);
                    }
                }
                require_segments_at(&tr, admissions, members).await?;
                let key = barrier_key(leader);
                let value = plan.barrier(leader);
                match tr.get(&key, false).await? {
                    Some(saved) if saved.as_ref() == value => {}
                    Some(_) => return Err(CatalogError::Corrupt("分页正文原屏障观察不可替换")),
                    None => tr.set(&key, &value),
                }
                Ok(())
            }
            .await;
            requests::retry_result(result)
        })
        .await??;
    Ok(())
}

#[cfg(test)]
pub(in super::super) async fn resume(
    catalog: &ManagedCatalog,
    leader: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: crate::scsi::reservation::ReservationKey,
    #[cfg(test)] stop_after: Option<usize>,
) -> Result<()> {
    let tr = catalog.db.create_trx()?;
    let namespace = volume_write_binding::require_deferred_checkpoint_writer_at(
        &tr,
        &leader.library_serial,
        route,
        epoch,
        leader.volume_id,
        reservation,
    )
    .await?;
    if namespace != leader.namespace {
        return Err(CatalogError::OwnerFenced);
    }
    let group = deferred_group_rows(&tr, leader).await?;
    if group
        .first()
        .is_none_or(|first| first.original != *leader || !first.paged_registration)
    {
        return Err(CatalogError::Incomplete);
    }
    let admissions = group.iter().collect::<Vec<_>>();
    super::super::super::require_exact_group_at(&tr, &admissions).await?;
    let raw = tr
        .get(&guard_key(leader), false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let plan = Plan::decode(leader, &raw)?;
    if plan.members.len() != admissions.len() {
        return Err(CatalogError::Corrupt("分页正文原登记预约不同"));
    }
    plan.require_barrier_at(&tr, leader).await?;
    let rows = read_page(
        &tr,
        &group_key(leader),
        None,
        super::super::super::MAX_PAGED_GROUP_FILES + 2,
        false,
    )
    .await?;
    let mut pages = rows.items;
    if rows.next.is_some() || pages.pop() != Some((guard_key(leader), plan.raw.clone())) {
        return Err(CatalogError::Corrupt("分页正文原登记成员清单不同"));
    }
    paged_manifest::expand(&group_key(leader), &plan.manifest, &pages)?;
    let large = if group[0].original.expected_size > MAX_UPLOAD_DIGEST_BYTES {
        Some(Member::load_at(&tr, &plan, leader, 0, &group[0]).await?)
    } else {
        None
    };
    drop(tr);
    if let Some(member) = large {
        let source = DeferredBodySource::from_evidence(&member.evidence, &member.debt)?;
        let (binding, _) = body_layouts::CopyLayoutBinding::from_deferred(&source)?;
        body_layouts::paged_digests::verify(catalog, &binding).await?;
        segment_proof::verify_large(catalog, &member.evidence.admission, member.segment_seal)
            .await?;
    }
    let admissions = &admissions;
    let plan = &plan;
    if stop_after == Some(0) {
        return Err(CatalogError::Client(foundationdb::FdbError::from_code(
            1021,
        )));
    }
    for (ordinal, admission) in group.iter().enumerate() {
        catalog
            .db
            .run(|tr, _| async move {
                set_retry_budget(&tr)?;
                let result = async {
                    super::super::super::require_exact_group_at(&tr, admissions).await?;
                    plan.require_guard_at(&tr, leader).await?;
                    plan.require_barrier_at(&tr, leader).await?;
                    let member = Member::load_at(&tr, plan, leader, ordinal, admission).await?;
                    member
                        .evidence
                        .require_recovered_registration_at(&tr, route, epoch, reservation)
                        .await?;
                    if admission.original.expected_size > MAX_UPLOAD_DIGEST_BYTES {
                        segment_proof::require_large_terminal_at(
                            &tr,
                            admission,
                            member.segment_seal,
                        )
                        .await?;
                    } else {
                        let proofs = segment_proof::load_seals_at(&tr, admissions).await?;
                        if proofs[ordinal].seal != member.segment_seal {
                            return Err(CatalogError::Corrupt("分页正文原分段证明不同"));
                        }
                    }
                    member
                        .debt
                        .store_immutable_at(&member.evidence, &tr, &member.digests)
                        .await?;
                    Ok(())
                }
                .await;
                requests::retry_result(result)
            })
            .await??;
        if stop_after == Some(ordinal + 1) {
            return Err(CatalogError::Client(foundationdb::FdbError::from_code(
                1021,
            )));
        }
    }
    catalog
        .db
        .run(|tr, _| async move {
            set_retry_budget(&tr)?;
            let result = async {
                super::super::super::require_exact_group_at(&tr, admissions).await?;
                volume_write_binding::require_deferred_checkpoint_writer_at(
                    &tr,
                    &leader.library_serial,
                    route,
                    epoch,
                    leader.volume_id,
                    reservation,
                )
                .await?;
                plan.require_barrier_at(&tr, leader).await?;
                // The exact sealed manifest is a replayable acknowledgement of
                // the prior final transaction. It must still be the original one.
                if let Some(saved) = tr.get(&group_key(leader), false).await? {
                    if saved.as_ref() != plan.manifest || has_guard_at(&tr, leader).await? {
                        return Err(CatalogError::Corrupt("分页正文原登记封存不同"));
                    }
                    load_ordered_group(&tr, leader)
                        .await?
                        .ok_or(CatalogError::Incomplete)?;
                    return Ok(());
                }
                plan.require_guard_at(&tr, leader).await?;
                let mut members = Vec::with_capacity(admissions.len());
                for admission in admissions.iter() {
                    let (proof, debt) = IndexDebt::load_at(&tr, &admission.original)
                        .await?
                        .ok_or(CatalogError::Incomplete)?;
                    proof
                        .require_recovered_registration_at(&tr, route, epoch, reservation)
                        .await?;
                    if proof.admission.encode() != admission.encode() {
                        return Err(CatalogError::Corrupt("分页正文原登记证明不同"));
                    }
                    members.push((proof, debt));
                }
                let refs = members
                    .iter()
                    .map(|(proof, debt)| (proof, debt))
                    .collect::<Vec<_>>();
                let (manifest, pages) =
                    build_group_manifest(&refs, DeferredManifestFormat::PagedRegistration)?;
                if manifest != plan.manifest {
                    return Err(CatalogError::Corrupt("分页正文原登记清单不同"));
                }
                plan.require_pages_at(&tr, leader, &pages).await?;
                tr.set(&group_key(leader), &manifest);
                tr.clear(&guard_key(leader));
                let prefix = stage_prefix(leader);
                tr.clear_range(&prefix, &prefix_end(&prefix));
                segment_proof::clear_at(&tr, leader);
                Ok(())
            }
            .await;
            requests::retry_result(result)
        })
        .await??;
    Ok(())
}

#[cfg(test)]
impl ManagedCatalog {
    /// Construct a canonical legacy manifest for the exact original evidence.
    /// A version mismatch must fail even when every page checksum agrees.
    pub(in crate::managed_catalog) async fn fixture_downgrade_paged_registration_manifest(
        &self,
        leader: &ActiveFileIntent,
    ) -> Result<paged_manifest::Rows> {
        let tr = self.db.create_trx()?;
        let key = group_key(leader);
        let (original, mut original_pages) = paged_manifest::read_group_at(&tr, &key)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let members = load_ordered_group(&tr, leader)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let refs = members
            .iter()
            .map(|(evidence, debt)| (evidence, debt))
            .collect::<Vec<_>>();
        let (legacy, pages) =
            build_group_manifest(&refs, DeferredManifestFormat::AuthoritativePages)?;
        assert_eq!(
            original_pages
                .iter()
                .map(|(key, _)| key)
                .collect::<Vec<_>>(),
            pages.iter().map(|(key, _)| key).collect::<Vec<_>>()
        );
        tr.set(&key, &legacy);
        for (key, value) in pages {
            tr.set(&key, &value);
        }
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        original_pages.insert(0, (key, original));
        Ok(original_pages)
    }

    pub(in crate::managed_catalog) async fn fixture_paged_registration_progress(
        &self,
        intents: &[ActiveFileIntent],
    ) -> Result<usize> {
        let tr = self.db.create_trx()?;
        let mut count = 0;
        for intent in intents {
            count += usize::from(IndexDebt::load_at(&tr, intent).await?.is_some());
        }
        Ok(count)
    }

    pub(in crate::managed_catalog) fn fixture_paged_registration_keys(
        &self,
        leader: &ActiveFileIntent,
    ) -> [Vec<u8>; 2] {
        [
            barrier_key(leader),
            member_page_key(&member_prefix(leader, 2), 0),
        ]
    }
}
