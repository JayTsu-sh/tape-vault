//! Immutable original library membership. The bounded certificate can be
//! read in one FDB point request. Its root commits to the canonical member
//! order, scope and exact mode-independent routes; mutable owner authority
//! remains in the live route verifier.
use super::*;

const MAGIC: &[u8; 4] = b"RSC1";
const HEADER_BYTES: usize = 4 + 16 + 8 + 4 + 16 + 32 + 2;
const ROUTE_BYTES: usize = 73;
const MAX_SERIAL_BYTES: usize = 64;
const MAX_CERT_BYTES: usize =
    HEADER_BYTES + MAX_SCOPE_LIBRARIES * (2 + MAX_SERIAL_BYTES + ROUTE_BYTES);

fn certificate_key(namespace: Uuid, floor: ReaderFloor) -> Vec<u8> {
    [
        compact_scope_prefix(namespace).as_slice(),
        &floor.generation.to_be_bytes(),
        floor.activation.as_bytes(),
    ]
    .concat()
}

fn invalid() -> CatalogError {
    CatalogError::Corrupt("格式兼容性权威原范围证书无效")
}

pub(super) struct ScopeCertificate {
    members: Vec<(String, ActiveLibraryRoute)>,
}

impl ScopeCertificate {
    fn decode(namespace: Uuid, floor: ReaderFloor, raw: &[u8]) -> Result<Self> {
        if !floor.compact
            || !(HEADER_BYTES..=MAX_CERT_BYTES).contains(&raw.len())
            || Sha256::digest(raw).as_slice() != floor.certificate_sha256
            || &raw[..4] != MAGIC
            || raw[4..20] != *namespace.as_bytes()
            || raw[20..28] != floor.generation.to_be_bytes()
            || raw[28..32] != floor.required_readers.to_be_bytes()
            || raw[32..48] != *floor.activation.as_bytes()
            || raw[48..80] == [0; 32]
        {
            return Err(invalid());
        }
        // The qualification digest is immutable and nonzero. Future
        // installation must prove the actual configured roster and boots;
        // simply recognizing this wire envelope enables no data capability.
        let count = u16::from_be_bytes(raw[80..82].try_into().unwrap()) as usize;
        if count == 0 || count > MAX_SCOPE_LIBRARIES {
            return Err(invalid());
        }
        let mut members = Vec::with_capacity(count);
        let mut leaves = Vec::with_capacity(count);
        let mut tail = &raw[HEADER_BYTES..];
        for ordinal in 0..count {
            let len =
                u16::from_be_bytes(tail.get(..2).ok_or_else(invalid)?.try_into().unwrap()) as usize;
            if len == 0 || len > MAX_SERIAL_BYTES || tail.len() < 2 + len + ROUTE_BYTES {
                return Err(invalid());
            }
            let name = &tail[2..2 + len];
            let serial = std::str::from_utf8(name).map_err(|_| invalid())?;
            control::validate_physical_serial(serial).map_err(|_| invalid())?;
            if members
                .last()
                .is_some_and(|(prev, _): &(String, ActiveLibraryRoute)| prev.as_str() >= serial)
            {
                return Err(invalid());
            }
            let identity = &tail[2 + len..2 + len + ROUTE_BYTES];
            let route = routing::decode_active(identity).map_err(|_| invalid())?;
            if route.route.namespace != namespace
                || routing::encode_active(route).as_slice() != identity
            {
                return Err(invalid());
            }
            leaves.push(member_leaf(
                namespace,
                floor.generation,
                count,
                ordinal,
                name,
                identity,
            ));
            members.push((serial.to_owned(), route));
            tail = &tail[2 + len + ROUTE_BYTES..];
        }
        if !tail.is_empty() || merkle_root(leaves) != floor.library_scope_sha256 {
            return Err(invalid());
        }
        Ok(Self { members })
    }

    pub(super) fn require_member(&self, serial: &str, identity: ActiveLibraryRoute) -> Result<()> {
        let i = self
            .members
            .binary_search_by(|(name, _)| name.as_str().cmp(serial))
            .map_err(|_| invalid())?;
        if self.members[i].1 != identity {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn count(&self) -> usize {
        self.members.len()
    }
}

fn member_leaf(
    namespace: Uuid,
    generation: u64,
    count: usize,
    ordinal: usize,
    name: &[u8],
    identity: &[u8],
) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"tape-rs/compact-scope-leaf/1")
        .chain_update(namespace.as_bytes())
        .chain_update(generation.to_be_bytes())
        .chain_update((count as u16).to_be_bytes())
        .chain_update((ordinal as u16).to_be_bytes())
        .chain_update((name.len() as u16).to_be_bytes())
        .chain_update(name)
        .chain_update(identity)
        .finalize()
        .into()
}

fn merkle_root(mut level: Vec<[u8; 32]>) -> [u8; 32] {
    // The leaf applies the exact count and ordinal. Duplicate the final
    // node on an odd level, with a distinct parent hash domain.
    while level.len() > 1 {
        level = level
            .chunks(2)
            .map(|pair| {
                Sha256::new()
                    .chain_update(b"tape-rs/compact-scope-node/1")
                    .chain_update(pair[0])
                    .chain_update(pair.get(1).copied().unwrap_or(pair[0]))
                    .finalize()
                    .into()
            })
            .collect();
    }
    level[0]
}

pub(super) async fn read_certificate(
    tr: &Transaction,
    namespace: Uuid,
    floor: ReaderFloor,
) -> Result<ScopeCertificate> {
    #[cfg(test)]
    CERTIFICATE_POINT_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let raw = tr
        .get(&certificate_key(namespace, floor), false)
        .await?
        .ok_or_else(invalid)?;
    ScopeCertificate::decode(namespace, floor, &raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed_catalog::authority_floor_tests::compact_members_fixture;

    fn fixture_route(namespace: Uuid, index: u8) -> ActiveLibraryRoute {
        ActiveLibraryRoute {
            route: routing::PreparedLibraryRoute {
                namespace,
                revision: 1,
            },
            frozen_index: 1,
            certificate_sha256: [index + 1; 32],
            initial_owner_epoch: 1,
        }
    }

    #[test]
    fn compact_scope_bounds_and_authenticates_canonical_members() {
        let namespace = Uuid::from_u128(1002);
        let names = (0..65).map(|i| format!("SCOPE-{i:02}")).collect::<Vec<_>>();
        let members = names
            .iter()
            .enumerate()
            .map(|(i, name)| (name.as_str(), fixture_route(namespace, i as u8)))
            .collect::<Vec<_>>();
        for count in [1, 2, 3, 63, 64] {
            let (_, cert, bytes) = compact_members_fixture(namespace, &members[..count]);
            let floor = ReaderFloor::decode(&bytes, b'G').unwrap();
            let scope = ScopeCertificate::decode(namespace, floor, &cert).unwrap();
            assert_eq!(scope.count(), count);
            for (serial, route) in &members[..count] {
                scope.require_member(serial, *route).unwrap();
            }
            assert!(
                scope
                    .require_member(members[count].0, members[count].1)
                    .is_err()
            );
            assert!(
                scope
                    .require_member(members[0].0, fixture_route(namespace, 99))
                    .is_err()
            );
            for offset in [0, 4, 20, 28, 32, 48, 60, 80, 82] {
                let mut corrupted = cert.clone();
                corrupted[offset] ^= 1;
                assert!(ScopeCertificate::decode(namespace, floor, &corrupted).is_err());
            }
            let mut wrong_root = bytes.clone();
            wrong_root[60] ^= 1;
            assert!(
                ScopeCertificate::decode(
                    namespace,
                    ReaderFloor::decode(&wrong_root, b'G').unwrap(),
                    &cert
                )
                .is_err()
            );
            assert!(ScopeCertificate::decode(Uuid::from_u128(1003), floor, &cert).is_err());
        }
        for invalid in [
            &members[..65],
            &[][..],
            &[members[1], members[0]],
            &[members[0], members[0]],
        ] {
            let (_, cert, bytes) = compact_members_fixture(namespace, invalid);
            let floor = ReaderFloor::decode(&bytes, b'G').unwrap();
            assert!(ScopeCertificate::decode(namespace, floor, &cert).is_err());
        }
    }
}
