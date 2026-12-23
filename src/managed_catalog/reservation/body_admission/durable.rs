//! Experimental durable-body record for ADR 0009. It is deliberately
//! unavailable to the ordinary S4 publication path until recovery and
//! deferred directory publication are implemented together.
use super::*;

const SUBTYPE: u8 = 11;
const DOMAIN: &[u8] = b"tape-rs/durable-body-proof/1";

struct DurableBodyEvidence {
    admission: BodyAppendAdmission,
    receipt: CommitReceipt,
}

impl DurableBodyEvidence {
    fn confirm(
        written: VerifiedBodyAppend<'_>,
        volume: &mut LtfsVolume<'_>,
    ) -> crate::error::Result<Self> {
        use crate::error::TapeError;
        let (admission, receipt) = written.parts();
        let verified = (|| {
            if !admission
                .original
                .expected_size
                .is_multiple_of(u64::from(admission.block_size))
            {
                return Err(TapeError::Refused {
                    reason: "实验正文屏障仅接受完整固定记录".into(),
                });
            }
            let path = admission
                .original
                .ltfs_path()
                .map_err(|error| TapeError::Catalog(error.to_string()))?;
            admission.require_written(volume, &path, receipt)?;
            Ok(())
        })();
        if let Err(error) = verified {
            volume.freeze_original_body_confirmation(&error);
            return Err(error);
        }
        volume.persist_original_body_append(admission.reservation, admission.end_block)?;
        Ok(Self {
            admission: admission.clone(),
            receipt: receipt.clone(),
        })
    }

    fn key(&self) -> Vec<u8> {
        key_for(&self.admission.original)
    }

    fn encode(&self) -> Vec<u8> {
        let original = self.admission.encode();
        let receipt = requests::encode_intent(&self.receipt, 0);
        let mut payload = vec![1];
        payload.extend_from_slice(&(original.len() as u32).to_be_bytes());
        payload.extend_from_slice(&original);
        payload.extend_from_slice(&receipt);
        let mut hash = Sha256::new();
        hash.update(DOMAIN);
        hash.update(self.key());
        hash.update(&payload);
        let mut value = hash.finalize().to_vec();
        value.extend_from_slice(&payload);
        value
    }

    fn decode(intent: &ActiveFileIntent, raw: &[u8]) -> Result<Self> {
        let corrupt = || CatalogError::Corrupt("正文持久化证明记录无效");
        if !(37 + 33..=37 + 169 + 8192 + 8192).contains(&raw.len()) || raw[32] != 1 {
            return Err(corrupt());
        }
        let len = u32::from_be_bytes(raw[33..37].try_into().expect("validated header")) as usize;
        let end = 37usize
            .checked_add(len)
            .filter(|end| *end < raw.len())
            .ok_or_else(corrupt)?;
        let admission = BodyAppendAdmission::decode(
            &raw[37..end],
            intent.namespace,
            intent.request_epoch,
            intent.operation_id,
        )?;
        let receipt = requests::decode_intent(
            &raw[end..],
            intent.namespace,
            intent.request_epoch,
            intent.operation_id,
        )?;
        if admission.original != *intent
            || !matches_receipt(intent, &receipt)
            || receipt.owner_epoch != intent.owner_epoch
            || !intent
                .expected_size
                .is_multiple_of(u64::from(admission.block_size))
        {
            return Err(corrupt());
        }
        let evidence = Self { admission, receipt };
        if evidence.encode() != raw {
            return Err(corrupt());
        }
        Ok(evidence)
    }

    // Internal immutable insertion after the caller has checked the actual
    // current owner, original reservation and exact original admission row.
    async fn store_immutable_at(&self, tr: &Transaction) -> Result<bool> {
        let key = self.key();
        let raw = self.encode();
        Self::decode(&self.admission.original, &raw)?;
        if let Some(saved) = tr.get(&key, false).await? {
            Self::decode(&self.admission.original, &saved)?;
            if saved.as_ref() != raw {
                return Err(CatalogError::Corrupt("原正文持久化证明不可替换"));
            }
            return Ok(false);
        }
        tr.set(&key, &raw);
        Ok(true)
    }

    async fn store_at(&self, tr: &Transaction) -> Result<bool> {
        let receipt = &self.receipt;
        let (intent, _) = matching_at(tr, receipt)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if intent != self.admission.original || !claims_match(tr, &intent).await? {
            return Err(CatalogError::Corrupt("正文持久化证明原预约或目标占用不符"));
        }
        if tr.get(&volume_key(&intent), false).await?.as_deref()
            != Some(intent.namespace.as_bytes())
        {
            return Err(CatalogError::Corrupt("正文持久化证明原预约卷倒排缺失"));
        }
        if tr
            .get(
                &op_key(
                    receipt.namespace,
                    receipt.request_epoch,
                    receipt.operation_id,
                ),
                false,
            )
            .await?
            .is_some()
            || tr
                .get(&requests::intent_key(receipt), false)
                .await?
                .is_some()
            || tr.get(&upgraded_key(&intent), false).await?.is_some()
            || tr
                .get(&active_batch::claim_key(receipt), false)
                .await?
                .is_some()
        {
            return Err(CatalogError::Invalid(
                "正文持久化证明原尝试已经进入其他发布状态",
            ));
        }
        let current = active_volume::request_current_index(tr, &self.receipt)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if active_volume::recovery_active(tr, self.receipt.volume_id).await? {
            return Err(CatalogError::Incomplete);
        }
        self.admission
            .require_current(tr, &self.admission.original, current)
            .await?;
        require_available(tr, &self.admission.original, Some(&self.admission), true).await?;
        self.store_immutable_at(tr).await
    }
}

#[cfg(test)]
impl ManagedCatalog {
    pub(in crate::managed_catalog) async fn fixture_register_durable_body_evidence(
        &self,
        admission: &BodyAppendAdmission,
        receipt: &CommitReceipt,
    ) -> Result<bool> {
        let evidence = DurableBodyEvidence {
            admission: admission.clone(),
            receipt: receipt.clone(),
        };
        let tr = self.db.create_trx()?;
        let inserted = evidence.store_at(&tr).await?;
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(inserted)
    }
}

fn key_for(intent: &ActiveFileIntent) -> Vec<u8> {
    let mut key = key(BODY_LAYOUT_KIND);
    key.extend_from_slice(intent.namespace.as_bytes());
    key.push(SUBTYPE);
    key.extend_from_slice(intent.volume_id.as_bytes());
    key.extend_from_slice(&intent.request_epoch.to_be_bytes());
    key.extend_from_slice(intent.operation_id.as_bytes());
    key
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ltfs::mkltfs::{MkltfsOptions, mkltfs};
    use crate::scsi::onboarding_test_fixture::{SimCartridge, SimLibrary};
    use crate::scsi::reservation::{ReservationKey, fence};

    fn fixture() -> (SimLibrary, ActiveFileIntent, ActiveLibraryRoute) {
        let library = SimLibrary::new(1, 2, 1);
        library
            .insert_cartridge(SimCartridge::blank("D00001L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("D00001L8", 0).unwrap();
        let (intent, route, _) = super::super::tests::original();
        (library, intent, route)
    }

    #[test]
    fn successful_zero_filemark_proves_original_aligned_body_without_index_commit() {
        let (library, mut intent, route) = fixture();
        let device = library.drive(0);
        mkltfs(&device, &MkltfsOptions::default()).unwrap();
        let reservation = ReservationKey::new(1, 1);
        fence(&device, reservation).unwrap();
        let mut volume = LtfsVolume::mount(&device).unwrap();
        volume.set_reservation_guard(Some(reservation));
        let start = volume.body_append_start().unwrap();
        let data = vec![0x39; 8 * 1024 * 1024];
        intent.volume_id = start.index.volume_uuid;
        intent.volume_generation = start.index.generation + 1;
        intent.expected_size = data.len() as u64;
        intent.expected_digest = ContentDigest::Sha256(Sha256::digest(&data).into());
        let admission = BodyAppendAdmission::new(route, Uuid::new_v4(), &start, &intent).unwrap();
        volume
            .append_managed_file("/body", &mut &data[..], None, intent.expected_size, 8)
            .unwrap();
        let prepared =
            crate::managed_catalog::prepare_active_file(&volume, "/body", &intent).unwrap();
        let written = admission
            .require_written(&volume, "/body", &prepared.receipt)
            .unwrap();
        let evidence = DurableBodyEvidence::confirm(written, &mut volume).unwrap();
        assert_eq!(volume.committed_index_construct(), start.index);
        assert!(volume.index().find_file("/body").is_none());
        assert_eq!(volume.append_position(), admission.end_block);
        let value = evidence.encode();
        assert_eq!(
            DurableBodyEvidence::decode(&intent, &value)
                .unwrap()
                .encode(),
            value
        );
        let mut corrupt = value.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 1;
        assert!(DurableBodyEvidence::decode(&intent, &corrupt).is_err());
        // No implicit unmount/commit: this is solely the experimental
        // durable body evidence, while the current physical index is old.
        library.power_cut();
        use crate::scsi::onboarding_test_fixture::LogicalObject;
        let cartridge = library.cartridge("D00001L8").unwrap();
        let dp = &cartridge.partitions[1];
        assert_eq!(dp.flushed, admission.end_block as usize);
        let mut hash = Sha256::new();
        for record in &dp.objects[admission.start_block as usize..admission.end_block as usize] {
            let LogicalObject::Record(bytes) = record else {
                panic!("body range contained a filemark");
            };
            hash.update(bytes);
        }
        assert_eq!(
            <[u8; 32]>::from(hash.finalize()),
            <[u8; 32]>::from(Sha256::digest(&data))
        );
    }

    #[test]
    fn failed_barrier_never_mints_durable_evidence() {
        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
        for position_failure in [true, false] {
            let (library, mut intent, route) = fixture();
            let device = library.drive(0);
            mkltfs(&device, &MkltfsOptions::default()).unwrap();
            let reservation = ReservationKey::new(1, 1);
            fence(&device, reservation).unwrap();
            let mut volume = LtfsVolume::mount(&device).unwrap();
            volume.set_reservation_guard(Some(reservation));
            let start = volume.body_append_start().unwrap();
            let data = vec![0x42; start.block_size as usize];
            intent.volume_id = start.index.volume_uuid;
            intent.volume_generation = start.index.generation + 1;
            intent.expected_size = data.len() as u64;
            intent.expected_digest = ContentDigest::Sha256(Sha256::digest(&data).into());
            let admission =
                BodyAppendAdmission::new(route, Uuid::new_v4(), &start, &intent).unwrap();
            volume
                .append_managed_file("/body", &mut &data[..], None, intent.expected_size, 8)
                .unwrap();
            let prepared =
                crate::managed_catalog::prepare_active_file(&volume, "/body", &intent).unwrap();
            let written = admission
                .require_written(&volume, "/body", &prepared.receipt)
                .unwrap();
            if position_failure {
                crate::tape::commands::TapeDrive::new(&device)
                    .locate(1, admission.start_block, true)
                    .unwrap();
            } else {
                device.inject(Fault {
                    opcode: crate::scsi::cdb::opcode::WRITE_FILEMARKS_6,
                    action: FaultAction::CheckCondition {
                        sense_key: 3,
                        asc: 0x0c,
                        ascq: 0,
                    },
                    after: 0,
                    remaining: 1,
                });
            }
            assert!(DurableBodyEvidence::confirm(written, &mut volume).is_err());
            assert!(volume.sync_batch().is_err());
            assert_eq!(volume.committed_index_construct(), start.index);
            library.power_cut();
            let cartridge = library.cartridge("D00001L8").unwrap();
            if !position_failure {
                assert!(cartridge.partitions[1].objects.len() < admission.end_block as usize);
            }
        }
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB；验证原正文持久证明重复登记及冲突"]
    async fn immutable_proof_replay_rejects_other_receipt() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let (mut intent, route, start) = super::super::tests::original();
        intent.expected_size = u64::from(start.block_size);
        let admission = BodyAppendAdmission::new(route, Uuid::new_v4(), &start, &intent).unwrap();
        let mut receipt = receipt_stub(&intent);
        receipt.ltfs_file_uid = 10;
        let evidence = DurableBodyEvidence { admission, receipt };
        let tr = catalog.db.create_trx().unwrap();
        assert!(evidence.store_at(&tr).await.is_err());
        drop(tr);
        let tr = catalog.db.create_trx().unwrap();
        assert!(evidence.store_immutable_at(&tr).await.unwrap());
        tr.commit().await.unwrap();
        let tr = catalog.db.create_trx().unwrap();
        assert!(!evidence.store_immutable_at(&tr).await.unwrap());
        let mut other_receipt = evidence.receipt.clone();
        other_receipt.ltfs_file_uid += 1;
        let other = DurableBodyEvidence {
            admission: evidence.admission.clone(),
            receipt: other_receipt,
        };
        assert!(other.store_immutable_at(&tr).await.is_err());
        assert_eq!(
            tr.get(&evidence.key(), false)
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            evidence.encode()
        );
    }
}
