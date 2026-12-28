//! Persistent reader floor codec. A recognized authority envelope enables no
//! new data format. Producer selection, capability census and floor installation
//! are separate future control operations.
use super::*;
use sha2::{Digest, Sha256};

mod compact_scope;

/// A seal survives for the original namespace. Scope-changing control
/// transactions must conflict with its installation, even if a legacy
/// namespace state row has been damaged or is absent. No normal PUT calls
/// this range check.
pub(super) fn compact_scope_prefix(namespace: Uuid) -> Vec<u8> {
    [PREFIX, b"reader-scope/1/", namespace.as_bytes()].concat()
}

pub(super) async fn require_unsealed_scope(tr: &Transaction, namespace: Uuid) -> Result<()> {
    if requests::prefix_has_rows(tr, &compact_scope_prefix(namespace)).await? {
        return Err(CatalogError::Invalid(
            "命名空间已封存格式兼容性范围，禁止变更原范围",
        ));
    }
    Ok(())
}

#[cfg(test)]
static CERTIFICATE_POINT_READS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static FULL_SCOPE_SCANS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
pub(super) fn fixture_scope_read_counts() -> (usize, usize) {
    use std::sync::atomic::Ordering;
    (
        CERTIFICATE_POINT_READS.swap(0, Ordering::Relaxed),
        FULL_SCOPE_SCANS.swap(0, Ordering::Relaxed),
    )
}

// This binary understands the envelope itself. Shared-record and paged
// directory data formats still lack complete production support. Do not add
// their bits until all serving and recovery entry points support those formats.
const AUTHORITY_ENVELOPE: u32 = 1;
const MAX_SCOPE_LIBRARIES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ReaderFloor {
    compact: bool,
    generation: u64,
    required_readers: u32,
    activation: Uuid,
    certificate_sha256: [u8; 32],
    library_scope_sha256: [u8; 32],
}

impl ReaderFloor {
    pub(super) const BYTES: usize = 8 + 4 + 16 + 32 + 32;

    pub(super) fn decode(raw: &[u8], marker: u8) -> Result<Self> {
        if raw.len() != Self::BYTES {
            return Err(CatalogError::Corrupt("格式兼容性权威长度"));
        }
        let floor = Self {
            compact: match marker {
                b'F' => false,
                b'G' => true,
                _ => return Err(CatalogError::Corrupt("格式兼容性权威标记")),
            },
            generation: read_u64(&raw[..8]),
            required_readers: u32::from_be_bytes(
                raw[8..12].try_into().expect("checked floor length"),
            ),
            activation: uuid_from(&raw[12..28])?,
            certificate_sha256: raw[28..60].try_into().expect("checked floor length"),
            library_scope_sha256: raw[60..].try_into().expect("checked floor length"),
        };
        if floor.generation == 0
            || floor.activation.is_nil()
            || floor.certificate_sha256 == [0; 32]
            || floor.library_scope_sha256 == [0; 32]
            || floor.required_readers != AUTHORITY_ENVELOPE
        {
            return Err(CatalogError::Corrupt("格式兼容性权威无效或不支持"));
        }
        Ok(floor)
    }
}

pub(super) fn matches_active_state(
    raw: Option<&[u8]>,
    expected: Option<ReaderFloor>,
) -> Result<bool> {
    Ok(
        raw.map(decode_namespace_authority).transpose()?
            == Some((NamespaceState::Active, expected)),
    )
}

/// Direct namespace/catalog callers have no route in hand. Reuse their
/// existing namespace state read; only an installed floor requires checking
/// every original library in the bounded scope at the same read version.
pub(super) async fn read_namespace_state_at(
    tr: &Transaction,
    namespace: Uuid,
    snapshot: bool,
) -> Result<Option<NamespaceState>> {
    let state = tr.get(&namespace_key(namespace), snapshot).await?;
    let Some((state, floor)) = state
        .as_deref()
        .map(decode_namespace_authority)
        .transpose()?
    else {
        return Ok(None);
    };
    if let Some(floor) = floor {
        Box::pin(require_current_scope(tr, namespace, floor, None)).await?;
    }
    Ok(Some(state))
}

/// Verify the installed original scope for current authority. The compact
/// format uses one immutable certificate point read and the exact local
/// route, while F retains its original synchronous projection scan. No
/// producer installs either format; the G corruption/audit contract is
/// separate from legacy F's immediate sibling-row validation.
pub(super) async fn require_current_scope(
    tr: &Transaction,
    namespace: Uuid,
    floor: ReaderFloor,
    verified: Option<(&str, routing::LiveActiveRoute)>,
) -> Result<()> {
    if floor.compact {
        let certificate = compact_scope::read_certificate(tr, namespace, floor).await?;
        if let Some((serial, live)) = verified {
            certificate.require_member(serial, live.identity)?;
        }
        return Ok(());
    }
    Box::pin(require_library_scope(tr, namespace, floor, verified)).await
}

/// Validate the installed immutable scope. A routed caller may supply the
/// exact live route already verified locally in this transaction so the
/// original certificate/namespace owner proof isn't read twice for that route.
pub(super) async fn require_library_scope(
    tr: &Transaction,
    namespace: Uuid,
    floor: ReaderFloor,
    verified: Option<(&str, routing::LiveActiveRoute)>,
) -> Result<()> {
    #[cfg(test)]
    FULL_SCOPE_SCANS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let invalid = || CatalogError::Corrupt("格式兼容性权威与原物理带库范围不一致");
    let prefix = control::library_prefix(namespace);
    let page = read_page(tr, &prefix, None, MAX_SCOPE_LIBRARIES, false).await?;
    if page.items.is_empty() || page.next.is_some() {
        return Err(invalid());
    }
    let compact = if floor.compact {
        let certificate = compact_scope::read_certificate(tr, namespace, floor).await?;
        if certificate.count() != page.items.len() {
            return Err(invalid());
        }
        Some(certificate)
    } else {
        None
    };
    // The activation certificate's library scope digest must cover every
    // expected original route. Never infer scope solely from currently
    // present membership rows. Exclude mutable route mode from each identity.
    let mut hasher = Sha256::new()
        .chain_update(b"tape-rs/namespace-reader-floor/1")
        .chain_update(namespace.as_bytes())
        .chain_update((page.items.len() as u32).to_be_bytes());
    let mut seen_verified = verified.is_none();
    for (key, value) in page.items {
        if !value.is_empty() {
            return Err(invalid());
        }
        let serial =
            String::from_utf8(decode_name(&key[prefix.len()..])?).map_err(|_| invalid())?;
        control::validate_physical_serial(&serial).map_err(|_| invalid())?;
        if key != control::library_key(namespace, &serial) {
            return Err(invalid());
        }
        let raw = tr
            .get(&routing::active_key(&serial), false)
            .await?
            .ok_or_else(invalid)?;
        let live = routing::decode_live_active(&raw)?;
        if live.identity.route.namespace != namespace || live.floor != Some(floor) {
            return Err(invalid());
        }
        match verified {
            Some((verified_serial, verified_live)) if serial == verified_serial => {
                if live != verified_live {
                    return Err(invalid());
                }
                seen_verified = true;
            }
            _ => {
                routing::active_context_local(tr, &serial, live).await?;
            }
        }
        if let Some(ref certificate) = compact {
            certificate.require_member(&serial, live.identity)?;
        } else {
            hasher.update((serial.len() as u32).to_be_bytes());
            hasher.update(serial.as_bytes());
            hasher.update(routing::encode_active(live.identity));
        }
    }
    if !seen_verified
        || (compact.is_none() && hasher.finalize().as_slice() != floor.library_scope_sha256)
    {
        return Err(invalid());
    }
    Ok(())
}

impl ManagedCatalog {
    /// Explicit management audit of the exact current authority projection.
    /// Compact routed reads check their local route and immutable certificate;
    /// this audit additionally detects missing, extra or corrupted siblings.
    pub async fn audit_namespace_reader_floor_scope(&self, namespace: Uuid) -> Result<()> {
        let tr = self.db.create_trx()?;
        let raw = tr
            .get(&namespace_key(namespace), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let (_, floor) = decode_namespace_authority(&raw)?;
        let floor = floor.ok_or(CatalogError::Incomplete)?;
        require_library_scope(&tr, namespace, floor, None).await
    }
}
