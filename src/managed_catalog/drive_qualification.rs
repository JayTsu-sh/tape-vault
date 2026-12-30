//! Operator-attested physical acceptance. This is independent of a loaded
//! writer's short-lived routing hint and never grants command authority.
use super::*;
use serde::{Deserialize, Serialize};

/// Change this profile when the physical write or recovery contract changes.
/// Qualifications for an unrelated profile must never be used automatically.
pub const WRITE_QUALIFICATION_PROFILE: &str = "ltfs-fixed-512k-paged-shared-v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalWriteEvidence {
    /// SHA-256 of the retained hardware acceptance command/readback report.
    pub report_sha256: String,
    /// SHA-256 of the retained independent LTFS interoperability report.
    pub ltfs_report_sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalWriteScope {
    pub library_serial: String,
    pub drive_serial: String,
    pub vendor: String,
    pub product: String,
    pub firmware: String,
    /// Only the exact physically tested LTFS format is admitted.
    pub volume_uuid: Uuid,
    #[serde(default)]
    pub format_time: String,
    pub profile: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriveWriteQualification {
    pub scope: PhysicalWriteScope,
    pub paged_fixed: Option<PhysicalWriteEvidence>,
    pub shared_records: Option<PhysicalWriteEvidence>,
}

impl PhysicalWriteScope {
    pub(crate) fn validate(&self) -> Result<()> {
        self.validate_identity()?;
        if self.format_time.is_empty() {
            return Err(CatalogError::Invalid("物理写入资格缺少实带格式时间"));
        }
        Ok(())
    }

    pub(crate) fn validate_identity(&self) -> Result<()> {
        let text = |value: &str, max| {
            !value.is_empty()
                && value.len() <= max
                && value.trim() == value
                && value.bytes().all(|b| (0x20..=0x7e).contains(&b))
        };
        if !text(&self.library_serial, 128)
            || !text(&self.drive_serial, 128)
            || !text(&self.vendor, 8)
            || !text(&self.product, 16)
            || !text(&self.firmware, 4)
            || (!self.format_time.is_empty() && !text(&self.format_time, 128))
            || self.volume_uuid.is_nil()
            || self.profile != WRITE_QUALIFICATION_PROFILE
        {
            return Err(CatalogError::Invalid(
                "物理写入资格、介质身份或验收证据无效",
            ));
        }
        Ok(())
    }

    pub(crate) fn matches_label(&self, label: &crate::ltfs::label::LtfsLabel) -> bool {
        label.volume_uuid == self.volume_uuid
            && label.format_time == self.format_time
            && label.blocksize == 512 * 1024
            && label.index_partition == crate::ltfs::label::PART_INDEX
            && label.data_partition == crate::ltfs::label::PART_DATA
    }
}

impl DriveWriteQualification {
    fn encoded(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(self).map_err(|_| CatalogError::Invalid("物理写入资格编码失败"))
    }

    fn validate(&self) -> Result<()> {
        self.scope.validate()?;
        let digest = |value: &str| {
            value.len() == 64
                && value.bytes().all(|b| b.is_ascii_hexdigit())
                && value.bytes().any(|b| b != b'0')
        };
        let evidence = |e: &PhysicalWriteEvidence| {
            digest(&e.report_sha256) && e.ltfs_report_sha256.as_deref().is_none_or(digest)
        };
        if (self.paged_fixed.is_none() && self.shared_records.is_none())
            || !self.paged_fixed.as_ref().is_none_or(evidence)
            || !self
                .shared_records
                .as_ref()
                .is_none_or(|e| evidence(e) && e.ltfs_report_sha256.is_some())
        {
            return Err(CatalogError::Invalid("物理写入验收证据无效"));
        }
        Ok(())
    }
}

fn qualification_key(library: &str, drive: &str, volume: Uuid) -> Vec<u8> {
    let mut k = [key(b'!').as_slice(), b"physical-write-qualification/"].concat();
    append_component(&mut k, library.as_bytes());
    append_component(&mut k, drive.as_bytes());
    k.extend_from_slice(volume.as_bytes());
    k
}

impl ManagedCatalog {
    /// Administrative evidence ingestion, requiring trusted FDB write access.
    /// The caller must have independently reviewed the actual physical reports.
    /// A simulator result or the device's successful INQUIRY is insufficient.
    pub async fn record_drive_write_qualification(
        &self,
        record: &DriveWriteQualification,
    ) -> Result<()> {
        record.validate()?;
        let k = qualification_key(
            &record.scope.library_serial,
            &record.scope.drive_serial,
            record.scope.volume_uuid,
        );
        let value = record.encoded()?;
        self.db
            .run(|tr, _| {
                let k = k.clone();
                let value = value.clone();
                async move {
                    tr.set(&k, &value);
                    Ok(())
                }
            })
            .await?;
        Ok(())
    }

    /// Add shared-record evidence only to the exact reviewed paged record.
    /// An identical retry is safe after an unknown commit result.
    pub async fn extend_shared_write_qualification(
        &self,
        record: &DriveWriteQualification,
    ) -> Result<()> {
        record.validate()?;
        if record.paged_fixed.is_none() || record.shared_records.is_none() {
            return Err(CatalogError::Invalid("须同时提供原分页资格和共享验收证据"));
        }
        let key = qualification_key(
            &record.scope.library_serial,
            &record.scope.drive_serial,
            record.scope.volume_uuid,
        );
        let mut paged = record.clone();
        paged.shared_records = None;
        let expected = paged.encoded()?;
        let extended = record.encoded()?;
        self.db
            .run(|tr, _| {
                let (key, expected, extended) = (&key, &expected, &extended);
                async move {
                    // A concurrent change or revocation must conflict with this read.
                    let current = tr.get(key, false).await?;
                    let raw = current.as_ref().map(|v| v.as_ref());
                    if raw == Some(extended.as_slice()) {
                        return Ok(Ok(()));
                    }
                    if raw != Some(expected.as_slice()) {
                        return Ok(Err(CatalogError::Invalid(
                            "原分页资格已撤销、发生变化或已有其他共享证据，请重新核验",
                        )));
                    }
                    tr.set(key, extended);
                    Ok(Ok(()))
                }
            })
            .await?
    }

    pub async fn drive_write_qualification(
        &self,
        library: &str,
        drive: &str,
        volume: Uuid,
    ) -> Result<Option<DriveWriteQualification>> {
        self.lookup_drive_write_qualification(library, drive, volume, false)
            .await
    }

    /// A physical trial may bootstrap only on an absent key. In that case
    /// an unsupported profile must surface as invalid, not as absence.
    pub(crate) async fn lookup_drive_write_qualification(
        &self,
        library: &str,
        drive: &str,
        volume: Uuid,
        require_known_profile: bool,
    ) -> Result<Option<DriveWriteQualification>> {
        let tr = self.db.create_trx()?;
        let Some(value) = tr
            .get(&qualification_key(library, drive, volume), false)
            .await?
        else {
            return Ok(None);
        };
        let record: DriveWriteQualification =
            serde_json::from_slice(&value).map_err(|_| CatalogError::Corrupt("物理写入资格"))?;
        // Unknown profiles fail closed after a physical contract change.
        if !require_known_profile && record.scope.profile != WRITE_QUALIFICATION_PROFILE {
            return Ok(None);
        }
        record.validate()?;
        if record.scope.library_serial != library
            || record.scope.drive_serial != drive
            || record.scope.volume_uuid != volume
        {
            return Err(CatalogError::Corrupt("物理写入资格身份"));
        }
        Ok(Some(record))
    }

    #[cfg(all(test, feature = "hardware-fault-tests"))]
    pub(crate) async fn fixture_replace_qualification(
        &self,
        scope: &PhysicalWriteScope,
        value: &[u8],
    ) {
        let key = qualification_key(
            &scope.library_serial,
            &scope.drive_serial,
            scope.volume_uuid,
        );
        let tr = self.db.create_trx().unwrap();
        tr.set(&key, value);
        tr.commit().await.unwrap();
    }

    /// Remove future admission at the next writer ownership boundary. Drain
    /// and release that owner first when immediate revocation is required.
    pub async fn revoke_drive_write_qualification(
        &self,
        library: &str,
        drive: &str,
        volume: Uuid,
    ) -> Result<()> {
        let k = qualification_key(library, drive, volume);
        self.db
            .run(|tr, _| {
                let k = k.clone();
                async move {
                    tr.clear(&k);
                    Ok(())
                }
            })
            .await?;
        Ok(())
    }
}
