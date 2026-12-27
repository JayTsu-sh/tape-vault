//! Typed references in existing active target and original result indexes.
//! Paged references are decoded but cannot authorize serving before the
//! complete paged visibility and compatibility protocols are implemented.
use super::*;

const LOCATOR_VERSION: u8 = 2;
const TERMINAL_VERSION: u8 = 3;
const PAYLOAD_LEN: usize = 260;
const RECORD_LEN: usize = PAYLOAD_LEN + 32;
const DOMAIN: &[u8] = b"tape-rs/paged-target-reference/2";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Purpose {
    Path,
    File,
    Reverse,
    Result,
}

impl Purpose {
    fn tag(self) -> u8 {
        match self {
            Self::Path => b'l',
            Self::File => b'n',
            Self::Reverse => b'v',
            Self::Result => b'o',
        }
    }

    fn version(self) -> u8 {
        match self {
            Self::Result => TERMINAL_VERSION,
            _ => LOCATOR_VERSION,
        }
    }
}

/// Deferred copies have no S4 index generation. Their group identity is the
/// original durable leader key, while the ordinal selects one exact member.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PagedTargetReference {
    namespace: Uuid,
    volume: Uuid,
    leader_epoch: u64,
    leader_operation: Uuid,
    request_epoch: u64,
    operation: Uuid,
    file: Uuid,
    copy: Uuid,
    parent: Uuid,
    name_sha: [u8; 32],
    ordinal: u16,
    root_sha: [u8; 32],
    source_sha: [u8; 32],
    request_sha: [u8; 32],
}

fn corrupt() -> CatalogError {
    CatalogError::Corrupt("分页目标定位记录身份或封印无效")
}

impl PagedTargetReference {
    fn decode(key: &[u8], raw: &[u8], purpose: Purpose) -> Result<Self> {
        if raw.len() != RECORD_LEN || raw[0] != purpose.version() || raw[1] != purpose.tag() {
            return Err(corrupt());
        }
        use sha2::{Digest, Sha256};
        let digest = Sha256::new()
            .chain_update(DOMAIN)
            .chain_update(key)
            .chain_update(&raw[..PAYLOAD_LEN])
            .finalize();
        if digest.as_slice() != &raw[PAYLOAD_LEN..] {
            return Err(corrupt());
        }
        let reference = Self {
            namespace: uuid_from(&raw[2..18])?,
            volume: uuid_from(&raw[18..34])?,
            leader_epoch: read_u64(&raw[34..42]),
            leader_operation: uuid_from(&raw[42..58])?,
            request_epoch: read_u64(&raw[58..66]),
            operation: uuid_from(&raw[66..82])?,
            file: uuid_from(&raw[82..98])?,
            copy: uuid_from(&raw[98..114])?,
            parent: uuid_from(&raw[114..130])?,
            name_sha: raw[130..162].try_into().expect("fixed digest"),
            ordinal: u16::from_be_bytes(raw[162..164].try_into().expect("fixed ordinal")),
            root_sha: raw[164..196].try_into().expect("fixed digest"),
            source_sha: raw[196..228].try_into().expect("fixed digest"),
            request_sha: raw[228..260].try_into().expect("fixed digest"),
        };
        if [
            reference.namespace,
            reference.volume,
            reference.leader_operation,
            reference.operation,
            reference.file,
            reference.copy,
        ]
        .iter()
        .any(Uuid::is_nil)
            || reference.leader_epoch == 0
            || reference.request_epoch == 0
            || usize::from(reference.ordinal) >= reservation::MAX_PAGED_GROUP_FILES
            || (reference.ordinal == 0)
                != ((reference.leader_epoch, reference.leader_operation)
                    == (reference.request_epoch, reference.operation))
            || [
                reference.name_sha,
                reference.root_sha,
                reference.source_sha,
                reference.request_sha,
            ]
            .contains(&[0; 32])
        {
            return Err(corrupt());
        }
        reference.require_key(key, purpose)?;
        Ok(reference)
    }

    #[cfg(test)]
    pub(super) fn for_member(
        leader: &physical::ActiveFileIntent,
        original: &physical::ActiveFileIntent,
        receipt: &CommitReceipt,
        ordinal: usize,
        root_sha: [u8; 32],
        source_sha: [u8; 32],
    ) -> Self {
        use sha2::{Digest, Sha256};
        Self {
            namespace: original.namespace,
            volume: original.volume_id,
            leader_epoch: leader.request_epoch,
            leader_operation: leader.operation_id,
            request_epoch: original.request_epoch,
            operation: original.operation_id,
            file: receipt.file_id,
            copy: receipt.copy_id,
            parent: receipt.parent,
            name_sha: Sha256::digest(&receipt.name).into(),
            ordinal: ordinal.try_into().expect("bounded member ordinal"),
            root_sha,
            source_sha,
            request_sha: original.request().fingerprint(),
        }
    }

    #[cfg(test)]
    pub(super) fn leader(self) -> (Uuid, Uuid, u64, Uuid) {
        (
            self.namespace,
            self.volume,
            self.leader_epoch,
            self.leader_operation,
        )
    }

    #[cfg(test)]
    pub(super) fn ordinal(self) -> usize {
        usize::from(self.ordinal)
    }

    #[cfg(test)]
    pub(super) fn staged_rows(self, name: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        use sha2::{Digest, Sha256};
        let mut rows = Vec::new();
        for (purpose, key) in [
            (
                Purpose::Path,
                active_batch::path_claim_key_for(self.namespace, self.parent, name),
            ),
            (
                Purpose::File,
                active_batch::file_claim_key_for(self.namespace, self.file),
            ),
            (
                Purpose::Reverse,
                [
                    active_batch::reverse_claim_prefix_for(self.volume).as_slice(),
                    self.namespace.as_bytes(),
                    self.file.as_bytes(),
                    self.copy.as_bytes(),
                ]
                .concat(),
            ),
            (
                Purpose::Result,
                op_key(self.namespace, self.request_epoch, self.operation),
            ),
        ] {
            let mut raw = vec![purpose.version(), purpose.tag()];
            for bytes in [
                self.namespace.as_bytes().as_slice(),
                self.volume.as_bytes(),
                &self.leader_epoch.to_be_bytes(),
                self.leader_operation.as_bytes(),
                &self.request_epoch.to_be_bytes(),
                self.operation.as_bytes(),
                self.file.as_bytes(),
                self.copy.as_bytes(),
                self.parent.as_bytes(),
                &self.name_sha,
                &self.ordinal.to_be_bytes(),
                &self.root_sha,
                &self.source_sha,
                &self.request_sha,
            ] {
                raw.extend_from_slice(bytes);
            }
            let digest = Sha256::new()
                .chain_update(DOMAIN)
                .chain_update(&key)
                .chain_update(&raw)
                .finalize();
            raw.extend_from_slice(&digest);
            if Self::decode(&key, &raw, purpose)? != self {
                return Err(corrupt());
            }
            rows.push((key, raw));
        }
        Ok(rows)
    }

    fn require_key(&self, key: &[u8], purpose: Purpose) -> Result<()> {
        let expected = match purpose {
            Purpose::Path => {
                let prefix = active_batch::path_claim_prefix_for(self.namespace, self.parent);
                let suffix = key.strip_prefix(prefix.as_slice()).ok_or_else(corrupt)?;
                let name = decode_name(suffix)?;
                validate_name(&name).map_err(|_| corrupt())?;
                use sha2::{Digest, Sha256};
                if Sha256::digest(&name).as_slice() != self.name_sha {
                    return Err(corrupt());
                }
                active_batch::path_claim_key_for(self.namespace, self.parent, &name)
            }
            Purpose::File => active_batch::file_claim_key_for(self.namespace, self.file),
            Purpose::Reverse => [
                active_batch::reverse_claim_prefix_for(self.volume).as_slice(),
                self.namespace.as_bytes(),
                self.file.as_bytes(),
                self.copy.as_bytes(),
            ]
            .concat(),
            Purpose::Result => op_key(self.namespace, self.request_epoch, self.operation),
        };
        if expected != key {
            return Err(corrupt());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TargetReference {
    S4(active_batch::TargetLocator),
    Paged(PagedTargetReference),
}

impl TargetReference {
    fn decode(key: &[u8], raw: &[u8], purpose: Purpose) -> Result<Self> {
        if raw.first() == Some(&LOCATOR_VERSION) {
            return PagedTargetReference::decode(key, raw, purpose).map(Self::Paged);
        }
        active_batch::TargetLocator::decode(raw).map(Self::S4)
    }

    pub(super) fn path(key: &[u8], raw: &[u8]) -> Result<Self> {
        Self::decode(key, raw, Purpose::Path)
    }

    pub(super) fn file(key: &[u8], raw: &[u8]) -> Result<Self> {
        Self::decode(key, raw, Purpose::File)
    }

    pub(super) fn reverse(key: &[u8], raw: &[u8], volume: Uuid, file: Uuid) -> Result<Self> {
        if raw.first() == Some(&LOCATOR_VERSION) {
            return PagedTargetReference::decode(key, raw, Purpose::Reverse).map(Self::Paged);
        }
        active_batch::TargetLocator::decode_reverse(raw, volume, file).map(Self::S4)
    }

    pub(super) fn require_s4(self) -> Result<active_batch::TargetLocator> {
        match self {
            Self::S4(locator) => Ok(locator),
            Self::Paged(_) => Err(CatalogError::Incomplete),
        }
    }
}

#[cfg(test)]
pub(super) fn paged_result(key: &[u8], raw: &[u8]) -> Result<Option<PagedTargetReference>> {
    if raw.first() != Some(&TERMINAL_VERSION) {
        return Ok(None);
    }
    PagedTargetReference::decode(key, raw, Purpose::Result).map(Some)
}

/// Existing legacy result parsers continue to reject new records. Public
/// result retrieval recognizes a valid but unsupported reference explicitly.
pub(super) fn require_legacy_result(key: &[u8], raw: &[u8]) -> Result<()> {
    if raw.first() == Some(&TERMINAL_VERSION) {
        PagedTargetReference::decode(key, raw, Purpose::Result)?;
        return Err(CatalogError::Incomplete);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn fixture(purpose: Purpose) -> (Vec<u8>, Vec<u8>) {
        let namespace = Uuid::from_u128(1);
        let volume = Uuid::from_u128(2);
        let operation = Uuid::from_u128(3);
        let file = Uuid::from_u128(4);
        let copy = Uuid::from_u128(5);
        let parent = Uuid::from_u128(6);
        let key = match purpose {
            Purpose::Path => active_batch::path_claim_key_for(namespace, parent, b"test"),
            Purpose::File => active_batch::file_claim_key_for(namespace, file),
            Purpose::Reverse => [
                active_batch::reverse_claim_prefix_for(volume).as_slice(),
                namespace.as_bytes(),
                file.as_bytes(),
                copy.as_bytes(),
            ]
            .concat(),
            Purpose::Result => op_key(namespace, 7, operation),
        };
        let mut raw = vec![purpose.version(), purpose.tag()];
        raw.extend_from_slice(namespace.as_bytes());
        raw.extend_from_slice(volume.as_bytes());
        raw.extend_from_slice(&7u64.to_be_bytes());
        raw.extend_from_slice(operation.as_bytes());
        raw.extend_from_slice(&7u64.to_be_bytes());
        raw.extend_from_slice(operation.as_bytes());
        raw.extend_from_slice(file.as_bytes());
        raw.extend_from_slice(copy.as_bytes());
        raw.extend_from_slice(parent.as_bytes());
        raw.extend_from_slice(&Sha256::digest(b"test"));
        raw.extend_from_slice(&0u16.to_be_bytes());
        raw.extend_from_slice(&[8; 32]);
        raw.extend_from_slice(&[9; 32]);
        raw.extend_from_slice(&[10; 32]);
        reseal(&key, &mut raw);
        (key, raw)
    }

    fn reseal(key: &[u8], raw: &mut Vec<u8>) {
        raw.truncate(260);
        let digest = Sha256::new()
            .chain_update(b"tape-rs/paged-target-reference/2")
            .chain_update(key)
            .chain_update(raw.as_slice())
            .finalize();
        raw.extend_from_slice(&digest);
    }

    #[test]
    fn paged_reference_checks_scope_purpose_and_original_member_identity() {
        for purpose in [
            Purpose::Path,
            Purpose::File,
            Purpose::Reverse,
            Purpose::Result,
        ] {
            let (key, raw) = fixture(purpose);
            let reference = PagedTargetReference::decode(&key, &raw, purpose).unwrap();
            assert_eq!(reference.namespace, Uuid::from_u128(1));
            assert_eq!(reference.volume, Uuid::from_u128(2));
            assert_eq!(reference.operation, Uuid::from_u128(3));
            assert_eq!(reference.file, Uuid::from_u128(4));
            assert_eq!(reference.copy, Uuid::from_u128(5));
            assert_eq!(reference.ordinal, 0);
            assert_eq!(reference.root_sha, [8; 32]);
            assert_eq!(reference.source_sha, [9; 32]);
            assert_eq!(reference.request_sha, [10; 32]);

            let mut wrong_key = key.clone();
            *wrong_key.last_mut().unwrap() ^= 1;
            assert!(PagedTargetReference::decode(&wrong_key, &raw, purpose).is_err());
            let mut wrong_key_seal = raw.clone();
            reseal(&wrong_key, &mut wrong_key_seal);
            assert!(PagedTargetReference::decode(&wrong_key, &wrong_key_seal, purpose).is_err());
            for other in [
                Purpose::Path,
                Purpose::File,
                Purpose::Reverse,
                Purpose::Result,
            ] {
                if other != purpose {
                    assert!(PagedTargetReference::decode(&key, &raw, other).is_err());
                }
            }
            for (offset, length) in [
                (2, 16),
                (18, 16),
                (34, 8),
                (42, 16),
                (58, 8),
                (66, 16),
                (82, 16),
                (98, 16),
                (130, 32),
                (164, 32),
                (196, 32),
                (228, 32),
            ] {
                let mut invalid = raw.clone();
                invalid[offset..offset + length].fill(0);
                reseal(&key, &mut invalid);
                assert!(PagedTargetReference::decode(&key, &invalid, purpose).is_err());
            }
            let mut ordinal = raw.clone();
            ordinal[162..164].copy_from_slice(&17u16.to_be_bytes());
            reseal(&key, &mut ordinal);
            assert!(PagedTargetReference::decode(&key, &ordinal, purpose).is_err());
            let mut changed = raw.clone();
            changed[164] ^= 1;
            assert!(PagedTargetReference::decode(&key, &changed, purpose).is_err());
            assert!(PagedTargetReference::decode(&key, &raw[..291], purpose).is_err());
            let mut unknown = raw.clone();
            unknown[0] = 9;
            reseal(&key, &mut unknown);
            assert!(PagedTargetReference::decode(&key, &unknown, purpose).is_err());
        }
    }

    #[test]
    fn legacy_target_and_result_references_keep_original_wire_meaning() {
        let batch = Uuid::from_u128(1);
        let volume = Uuid::from_u128(2);
        let operation = Uuid::from_u128(3);
        let file = Uuid::from_u128(4);
        let mut path = vec![1];
        path.extend_from_slice(batch.as_bytes());
        path.extend_from_slice(volume.as_bytes());
        path.extend_from_slice(&5u64.to_be_bytes());
        path.extend_from_slice(&6u64.to_be_bytes());
        path.extend_from_slice(operation.as_bytes());
        path.extend_from_slice(file.as_bytes());
        let expected = active_batch::TargetLocator {
            batch_id: batch,
            volume,
            generation: 5,
            request_epoch: 6,
            operation,
            file_id: file,
        };
        assert_eq!(
            TargetReference::path(b"legacy", &path)
                .unwrap()
                .require_s4()
                .unwrap(),
            expected
        );
        assert_eq!(
            TargetReference::file(b"legacy", &path)
                .unwrap()
                .require_s4()
                .unwrap(),
            expected
        );
        let mut reverse = vec![1];
        reverse.extend_from_slice(batch.as_bytes());
        reverse.extend_from_slice(&5u64.to_be_bytes());
        reverse.extend_from_slice(&6u64.to_be_bytes());
        reverse.extend_from_slice(operation.as_bytes());
        assert_eq!(
            TargetReference::reverse(b"legacy", &reverse, volume, file)
                .unwrap()
                .require_s4()
                .unwrap(),
            expected
        );
        for version in [None, Some(5)] {
            let terminal = requests::terminal_value(&[7; 32], version);
            require_legacy_result(b"legacy", &terminal).unwrap();
            assert_eq!(
                requests::terminal_result(&terminal, &[7; 32]).unwrap(),
                version.map_or(
                    PublishOutcome::RequestCancelled,
                    PublishOutcome::AlreadyApplied
                )
            );
        }
        let (key, raw) = fixture(Purpose::Result);
        assert!(matches!(
            require_legacy_result(&key, &raw),
            Err(CatalogError::Incomplete)
        ));
        assert!(requests::terminal_result(&raw, &[7; 32]).is_err());
        let (_, raw) = fixture(Purpose::Path);
        assert!(active_batch::TargetLocator::decode(&raw).is_err());
        let (_, raw) = fixture(Purpose::Reverse);
        assert!(active_batch::TargetLocator::decode_reverse(&raw, volume, file).is_err());
    }
}
