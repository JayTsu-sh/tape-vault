//! Isolated durable-format capability prerequisite. No production producer or
//! serving admission uses this experimental interface.
use super::*;
use serde::{Deserialize, Serialize};

const SHARED: u8 = 1;
const PAGED: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    cluster: Uuid,
    namespace: Uuid,
    volume: Uuid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Role {
    Owner,
    Metadata,
    Control,
    Offline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Participant {
    id: Uuid,
    role: Role,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Census {
    scope: Scope,
    revision: u64,
    participants: Vec<Participant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Boot {
    participant: Uuid,
    generation: u64,
    incarnation: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    scope: Scope,
    revision: u64,
    role: Role,
    boot: Boot,
    capabilities: u8,
    observed_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Activation {
    scope: Scope,
    revision: u64,
    operation: Uuid,
    capabilities: u8,
    boots: Vec<Boot>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Certificate {
    request: Activation,
    census: Census,
    observations: Vec<Registration>,
    observed_ms: u64,
}

const MAX_PARTICIPANTS: usize = 64;
const MAX_AGE_MS: u64 = 1000;
const MAX_RECORD_BYTES: usize = 64 * 1024;

fn corrupt() -> CatalogError {
    CatalogError::Corrupt("原格式能力证明记录不一致")
}

fn valid_capabilities(mask: u8) -> bool {
    mask & !(SHARED | PAGED) == 0
}

impl Scope {
    fn valid(self) -> bool {
        !self.cluster.is_nil() && !self.namespace.is_nil() && !self.volume.is_nil()
    }

    fn key(self, kind: u8) -> Vec<u8> {
        [
            PREFIX,
            &[0x87],
            b"format-capability/1/",
            self.cluster.as_bytes(),
            self.namespace.as_bytes(),
            self.volume.as_bytes(),
            &[kind],
        ]
        .concat()
    }
}

impl Census {
    fn valid(&self) -> bool {
        self.scope.valid()
            && self.revision != 0
            && !self.participants.is_empty()
            && self.participants.len() <= MAX_PARTICIPANTS
            && self.participants.iter().any(|p| p.role == Role::Owner)
            && self.participants.iter().all(|p| !p.id.is_nil())
            && self
                .participants
                .windows(2)
                .all(|pair| pair[0].id < pair[1].id)
    }

    fn require_registration(&self, registration: &Registration) -> Result<()> {
        if registration.scope != self.scope
            || registration.revision != self.revision
            || !registration.boot.valid()
            || registration.observed_ms == 0
            || !valid_capabilities(registration.capabilities)
            || !self.participants.contains(&Participant {
                id: registration.boot.participant,
                role: registration.role,
            })
        {
            return Err(CatalogError::Invalid("能力登记与已固定参与方身份不同"));
        }
        Ok(())
    }

    fn require_request(&self, request: &Activation) -> Result<()> {
        if request.scope != self.scope
            || request.revision != self.revision
            || request.operation.is_nil()
            || request.capabilities == 0
            || !valid_capabilities(request.capabilities)
            || request.boots.len() != self.participants.len()
            || self
                .participants
                .iter()
                .zip(&request.boots)
                .any(|(p, boot)| p.id != boot.participant || !boot.valid())
        {
            return Err(CatalogError::Invalid("格式能力申请与已固定参与方不同"));
        }
        Ok(())
    }
}

impl Boot {
    fn valid(self) -> bool {
        !self.participant.is_nil() && self.generation != 0 && !self.incarnation.is_nil()
    }
}

impl Registration {
    fn key(&self) -> Vec<u8> {
        registration_key(self.scope, self.boot.participant)
    }

    fn require_successor(&self, saved: &Self) -> Result<()> {
        if self == saved {
            return Ok(());
        }
        // The same process may publish a later readiness observation. A new
        // process incarnation advances its durable generation; a delayed
        // observation from the old boot cannot revive its capability.
        let same_generation = self.boot.generation == saved.boot.generation;
        let same_incarnation = self.boot.incarnation == saved.boot.incarnation;
        if self.observed_ms <= saved.observed_ms
            || self.boot.generation < saved.boot.generation
            || same_generation != same_incarnation
        {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(())
    }
}

impl Activation {
    fn key(&self) -> Vec<u8> {
        [self.scope.key(b'A'), self.operation.as_bytes().to_vec()].concat()
    }
}

impl Certificate {
    fn validate(&self) -> Result<()> {
        if !self.census.valid() {
            return Err(corrupt());
        }
        self.census.require_request(&self.request)?;
        if self.observed_ms == 0 || self.observations.len() != self.request.boots.len() {
            return Err(CatalogError::Incomplete);
        }
        for (boot, registration) in self.request.boots.iter().zip(&self.observations) {
            self.census.require_registration(registration)?;
            if *boot != registration.boot
                || registration.capabilities & self.request.capabilities
                    != self.request.capabilities
                || !self
                    .observed_ms
                    .checked_sub(registration.observed_ms)
                    .is_some_and(|age| age <= MAX_AGE_MS)
            {
                return Err(CatalogError::Incomplete);
            }
        }
        Ok(())
    }
}

fn registration_key(scope: Scope, participant: Uuid) -> Vec<u8> {
    [scope.key(b'R'), participant.as_bytes().to_vec()].concat()
}

fn encode<T: Serialize>(key: &[u8], value: &T) -> Result<Vec<u8>> {
    use sha2::{Digest, Sha256};
    let payload = serde_json::to_vec(value).map_err(|_| corrupt())?;
    let mut raw = b"FCP1".to_vec();
    raw.extend_from_slice(&payload);
    let digest = Sha256::new()
        .chain_update(b"tape-rs/format-capability/1")
        .chain_update(key)
        .chain_update(&raw)
        .finalize();
    raw.extend_from_slice(&digest);
    if raw.len() > MAX_RECORD_BYTES {
        return Err(corrupt());
    }
    Ok(raw)
}

fn decode<T: serde::de::DeserializeOwned + Serialize>(key: &[u8], raw: &[u8]) -> Result<T> {
    if !(36..=MAX_RECORD_BYTES).contains(&raw.len()) || !raw.starts_with(b"FCP1") {
        return Err(corrupt());
    }
    let value = serde_json::from_slice(&raw[4..raw.len() - 32]).map_err(|_| corrupt())?;
    if encode(key, &value)? != raw {
        return Err(corrupt());
    }
    Ok(value)
}

async fn census_at(tr: &Transaction, scope: Scope) -> Result<Census> {
    let key = scope.key(b'C');
    let raw = tr.get(&key, false).await?.ok_or(CatalogError::Incomplete)?;
    let census: Census = decode(&key, &raw)?;
    if census.scope != scope || !census.valid() {
        return Err(corrupt());
    }
    Ok(census)
}

impl ManagedCatalog {
    async fn fixture_register_format_census(&self, census: &Census) -> Result<()> {
        if !census.valid() {
            return Err(CatalogError::Invalid("格式能力参与方清单无效"));
        }
        let tr = self.db.create_trx()?;
        let key = census.scope.key(b'C');
        let value = encode(&key, census)?;
        if let Some(saved) = tr.get(&key, false).await? {
            if saved.as_ref() != value {
                return Err(CatalogError::IdempotencyMismatch);
            }
            return Ok(());
        }
        tr.set(&key, &value);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }

    async fn fixture_register_format_capability(&self, registration: &Registration) -> Result<()> {
        let tr = self.db.create_trx()?;
        let census = census_at(&tr, registration.scope).await?;
        census.require_registration(registration)?;
        let key = registration.key();
        if let Some(raw) = tr.get(&key, false).await? {
            let saved: Registration = decode(&key, &raw)?;
            census.require_registration(&saved).map_err(|_| corrupt())?;
            if saved.key() != key {
                return Err(corrupt());
            }
            registration.require_successor(&saved)?;
            if *registration == saved {
                return Ok(());
            }
        }
        tr.set(&key, &encode(&key, registration)?);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }

    /// Record eligibility only. Replay returns the original historical proof;
    /// it does not re-establish current freshness or enable a durable format.
    async fn fixture_seal_format_eligibility(
        &self,
        request: &Activation,
        now_ms: u64,
        lose_reply: bool,
    ) -> Result<Certificate> {
        let tr = self.db.create_trx()?;
        let census = census_at(&tr, request.scope).await?;
        census.require_request(request)?;
        let key = request.key();
        if let Some(raw) = tr.get(&key, false).await? {
            let certificate: Certificate = decode(&key, &raw)?;
            certificate.validate().map_err(|_| corrupt())?;
            if certificate.census != census || certificate.request != *request {
                return Err(CatalogError::IdempotencyMismatch);
            }
            return Ok(certificate);
        }
        let rows = read_page(&tr, &request.scope.key(b'R'), None, MAX_PARTICIPANTS, false).await?;
        if rows.next.is_some() || rows.items.len() != census.participants.len() {
            return Err(CatalogError::Incomplete);
        }
        let mut observations = Vec::with_capacity(rows.items.len());
        for (participant, (key, raw)) in census.participants.iter().zip(rows.items) {
            if key != registration_key(request.scope, participant.id) {
                return Err(corrupt());
            }
            let registration: Registration = decode(&key, &raw)?;
            if registration.key() != key {
                return Err(corrupt());
            }
            observations.push(registration);
        }
        let certificate = Certificate {
            request: request.clone(),
            census,
            observations,
            observed_ms: now_ms,
        };
        certificate.validate()?;
        tr.set(&key, &encode(&key, &certificate)?);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        if lose_reply {
            return Err(foundationdb::FdbError::from_code(1021).into());
        }
        Ok(certificate)
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER"]
async fn durable_format_capability_requires_all_roles_and_current_boots() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let scope = Scope {
        cluster: Uuid::new_v4(),
        namespace: Uuid::new_v4(),
        volume: Uuid::new_v4(),
    };
    let roles = [
        Role::Owner,
        Role::Owner,
        Role::Metadata,
        Role::Control,
        Role::Offline,
    ];
    let census = Census {
        scope,
        revision: 1,
        participants: roles
            .into_iter()
            .enumerate()
            .map(|(index, role)| Participant {
                id: Uuid::from_u128(index as u128 + 1),
                role,
            })
            .collect(),
    };
    catalog
        .fixture_register_format_census(&census)
        .await
        .unwrap();
    catalog
        .fixture_register_format_census(&census)
        .await
        .unwrap();
    let mut wrong_census = census.clone();
    wrong_census.revision += 1;
    assert!(matches!(
        catalog.fixture_register_format_census(&wrong_census).await,
        Err(CatalogError::IdempotencyMismatch)
    ));
    let boots: Vec<_> = census
        .participants
        .iter()
        .map(|participant| Boot {
            participant: participant.id,
            generation: 1,
            incarnation: Uuid::new_v4(),
        })
        .collect();
    let registrations: Vec<_> = census
        .participants
        .iter()
        .zip(&boots)
        .map(|(participant, boot)| Registration {
            scope,
            revision: census.revision,
            role: participant.role,
            boot: *boot,
            capabilities: SHARED | PAGED,
            observed_ms: 100,
        })
        .collect();
    let request = Activation {
        scope,
        revision: 1,
        operation: Uuid::new_v4(),
        capabilities: SHARED | PAGED,
        boots,
    };
    for registration in &registrations[..2] {
        catalog
            .fixture_register_format_capability(registration)
            .await
            .unwrap();
    }
    assert!(
        catalog
            .fixture_seal_format_eligibility(&request, 100, false)
            .await
            .is_err(),
        "owner-only quorum must not activate"
    );
    for registration in &registrations[2..] {
        catalog
            .fixture_register_format_capability(registration)
            .await
            .unwrap();
    }
    let certificate = catalog
        .fixture_seal_format_eligibility(&request, 100, false)
        .await
        .unwrap();
    assert_eq!(certificate.request, request);
    assert_eq!(certificate.census, census);
    assert_eq!(certificate.observations, registrations);
    // A certificate is immutable historical evidence. Losing its commit
    // response must not allow a new request to reuse its operation identity.
    let mut lost = request.clone();
    lost.operation = Uuid::new_v4();
    assert!(matches!(
        catalog.fixture_seal_format_eligibility(&lost, 100, true).await,
        Err(CatalogError::Client(error)) if error.code() == 1021
    ));
    let restarted = ManagedCatalog::open(Some(&cluster)).unwrap();
    let mut unsupported = registrations[2].clone();
    unsupported.boot.generation = 2;
    unsupported.boot.incarnation = Uuid::new_v4();
    unsupported.observed_ms = 101;
    unsupported.capabilities = SHARED;
    restarted
        .fixture_register_format_capability(&unsupported)
        .await
        .unwrap();
    let old = restarted
        .fixture_seal_format_eligibility(&lost, 101, false)
        .await
        .unwrap();
    assert_eq!(old.request, lost);
    assert_eq!(old.observations, registrations);
    let mut wrong = lost.clone();
    wrong.capabilities = SHARED;
    assert!(
        restarted
            .fixture_seal_format_eligibility(&wrong, 101, false)
            .await
            .is_err()
    );
    let mut fresh = request.clone();
    fresh.operation = Uuid::new_v4();
    assert!(
        restarted
            .fixture_seal_format_eligibility(&fresh, 101, false)
            .await
            .is_err(),
        "old boot cannot qualify a new decision"
    );
    fresh.boots[2] = unsupported.boot;
    assert!(
        restarted
            .fixture_seal_format_eligibility(&fresh, 101, false)
            .await
            .is_err(),
        "new boot lacks required paged support"
    );
    let mut delayed = registrations[2].clone();
    delayed.observed_ms = 102;
    assert!(
        restarted
            .fixture_register_format_capability(&delayed)
            .await
            .is_err(),
        "delayed previous boot cannot overwrite current one"
    );
    let mut wrong_role = unsupported.clone();
    wrong_role.role = Role::Owner;
    wrong_role.observed_ms = 102;
    assert!(
        restarted
            .fixture_register_format_capability(&wrong_role)
            .await
            .is_err()
    );
    let mut unknown = unsupported.clone();
    unknown.capabilities = 0x80;
    unknown.observed_ms = 102;
    assert!(
        restarted
            .fixture_register_format_capability(&unknown)
            .await
            .is_err()
    );
    let mut changed_instance = unsupported.clone();
    changed_instance.boot.incarnation = Uuid::new_v4();
    changed_instance.observed_ms = 102;
    assert!(
        restarted
            .fixture_register_format_capability(&changed_instance)
            .await
            .is_err()
    );
    let mut wrong_revision = unsupported.clone();
    wrong_revision.revision += 1;
    wrong_revision.observed_ms = 102;
    assert!(
        restarted
            .fixture_register_format_capability(&wrong_revision)
            .await
            .is_err()
    );
    let mut ready = unsupported;
    ready.capabilities = SHARED | PAGED;
    ready.observed_ms = 102;
    restarted
        .fixture_register_format_capability(&ready)
        .await
        .unwrap();
    assert!(
        restarted
            .fixture_seal_format_eligibility(&fresh, 1101, false)
            .await
            .is_err(),
        "all old readiness timestamps are stale"
    );
    assert!(
        restarted
            .fixture_seal_format_eligibility(&fresh, 101, false)
            .await
            .is_err(),
        "future readiness observation cannot qualify"
    );
    let next = restarted
        .fixture_seal_format_eligibility(&fresh, 102, false)
        .await
        .unwrap();
    assert_eq!(next.observations[2], ready);

    // Corrupt stored version at the persistence boundary. A reopened API
    // cannot accept the malformed certificate or capability registration.
    for (key, replay) in [
        (fresh.key(), true),
        (ready.key(), false),
        (scope.key(b'C'), true),
    ] {
        let tr = restarted.db.create_trx().unwrap();
        let original = tr.get(&key, false).await.unwrap().unwrap().to_vec();
        let mut invalid = original.clone();
        invalid[3] = b'9';
        tr.set(&key, &invalid);
        tr.commit().await.unwrap();
        let mut query = fresh.clone();
        if !replay {
            query.operation = Uuid::new_v4();
        }
        assert!(
            restarted
                .fixture_seal_format_eligibility(&query, 102, false)
                .await
                .is_err()
        );
        let tr = restarted.db.create_trx().unwrap();
        tr.set(&key, &original);
        tr.commit().await.unwrap();
        assert!(
            restarted
                .fixture_seal_format_eligibility(&query, 102, false)
                .await
                .is_ok()
        );
    }
}
