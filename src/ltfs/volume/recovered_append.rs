//! A takeover reads the physical head under both writer and reader authority.
//! Bind the writable tree to that independent, FDB-checked read before use.
use super::*;
use crate::ltfs::mam::vcr_is_valid;
use crate::ltfs::recovery::{TailKind, VerifiedDpIpHead};
use crate::scsi::{reservation::ReservationKey, transport::ScsiTransport};

pub(super) struct Witness {
    execution: (u64, usize),
    guarded_handle: uuid::Uuid,
    medium: Option<[u8; 32]>,
    vcr: Bytes,
    seek: bool,
}

impl Witness {
    fn matches_lane(&self, device: &dyn ScsiTransport) -> bool {
        device.execution_guard() == Some(self.execution)
            && device.guarded_handle_id() == Some(self.guarded_handle)
            && device.medium_change_token() == self.medium
    }

    fn verify(&self, device: &dyn ScsiTransport) -> Result<()> {
        let epoch = device.session_epoch();
        if epoch.is_none()
            || !self.matches_lane(device)
            || Mam::with_partition(device, 0).read_vcr_deferred()?.as_ref() != Some(&self.vcr)
            || device.session_epoch() != epoch
            || !self.matches_lane(device)
        {
            return Err(TapeError::ReadIntegrity("接管追加的介质或执行权证据已改变"));
        }
        Ok(())
    }
}

/// Cannot be resumed while the independent reader is still verifying the head.
pub(crate) struct RecoveringAppend {
    session: VolumeSession,
    witness: Witness,
}

/// Short-lived bridge between the two independent verifiers on one
/// exclusive drive. It is never stored in a reusable volume session.
pub(crate) struct Takeover {
    witness: Witness,
    key: ReservationKey,
    head: CommittedIndexConstruct,
    epoch: u64,
    records: recovery::TakeoverRecords,
}

impl Takeover {
    pub(crate) fn mount(
        device: &dyn ScsiTransport,
        key: ReservationKey,
    ) -> Result<(LtfsVolume<'_>, Option<Self>)> {
        let (Some(execution), Some(guarded_handle)) =
            (device.execution_guard(), device.guarded_handle_id())
        else {
            return Ok((LtfsVolume::mount(device)?, None));
        };
        let medium = device.medium_change_token();
        let Some(vcr) = Mam::with_partition(device, 0)
            .read_vcr_deferred()?
            .filter(|v| vcr_is_valid(v))
        else {
            return Ok((LtfsVolume::mount(device)?, None));
        };
        let witness = Witness {
            execution,
            guarded_handle,
            medium,
            vcr,
            seek: true,
        };
        let mut records = recovery::TakeoverRecords::default();
        let volume = LtfsVolume::mount_inner_observed(
            device,
            device,
            Some(&mut records),
            MountEvidence::Fresh,
            &RecoveryBudget::default(),
            false,
            false,
            |_, _| Ok(()),
        )?;
        if !records.matches(&volume.mount_chain)
            || !volume.recovery.chain_ok
            || volume.recovery.chain_truncated_by_budget
        {
            return Ok((volume, None));
        }
        let Some(epoch) = device.session_epoch() else {
            return Ok((volume, None));
        };
        witness.verify(device)?;
        let head = volume.committed_index_construct();
        Ok((
            volume,
            Some(Self {
                witness,
                key,
                head,
                epoch,
                records,
            }),
        ))
    }
}

impl LtfsVolume<'_> {
    /// A normal drive commit ended with a non-immediate closing filemark
    /// and S4. Use the device position, not the serialized XML byte count.
    pub(crate) fn confirm_drive_tail(&mut self) -> Result<u64> {
        self.ensure_writable()?;
        if self.dirty || self.reservation_guard.is_none() {
            return Err(TapeError::ReadIntegrity("没有受预留保护的已提交卷尾"));
        }
        self.drive.deferred_position(1, self.p1_write_head)?;
        if let (Some(execution), Some(vcr), Some(guarded_handle)) = (
            self.device.execution_guard(),
            self.commit_vcr.take(),
            self.device.guarded_handle_id(),
        ) {
            self.append_witness = Some(Witness {
                execution,
                guarded_handle,
                medium: self.device.medium_change_token(),
                vcr,
                seek: false,
            });
        }
        Ok(self.p1_write_head)
    }
}

impl VolumeSession {
    /// Only the serialized successful reader can bridge the expected position
    /// change. All other changes consume the original session.
    pub(crate) fn after_catalog_read(
        &mut self,
        device: &dyn ScsiTransport,
        start: Option<u64>,
        key: ReservationKey,
        vcr: &[u8],
        medium: Option<[u8; 32]>,
    ) -> bool {
        let (Some(witness), Some(end)) = (self.recovered_append.as_mut(), device.session_epoch())
        else {
            return false;
        };
        if start != Some(self.epoch)
            || self.identity != device.identity()
            || self.reservation_guard != Some(key)
            || !witness.matches_lane(device)
            || witness.medium != medium
            || witness.vcr.as_ref() != vcr
        {
            return false;
        }
        witness.seek = true;
        self.epoch = end;
        true
    }

    pub(crate) fn begin_append_verification(
        self,
        device: &dyn ScsiTransport,
        key: ReservationKey,
        label: &LtfsLabel,
    ) -> Result<Option<RecoveringAppend>> {
        let (Some(execution), Some(guarded_handle)) =
            (device.execution_guard(), device.guarded_handle_id())
        else {
            return Ok(None);
        };
        if !self.matches_device(device, key)
            || self.recovered_append.is_some()
            || self.dirty
            || !self.writable
            || !self.recovery.append_ok
            || self.recovery.dp.tail != TailKind::Complete
            || self.recovery.dp.eod != self.p1_write_head
            || self.recovery.append_position != Some(self.p1_write_head)
            || self
                .recovery
                .dp
                .last_index
                .as_ref()
                .map(CommittedIndexConstruct::recovered)
                != Some(self.committed_construct)
            || self.label.to_xml()? != label.to_xml()?
        {
            return Ok(None);
        }
        let medium = device.medium_change_token();
        let Some(vcr) = Mam::with_partition(device, 0)
            .read_vcr_deferred()?
            .filter(|v| vcr_is_valid(v))
        else {
            return Ok(None);
        };
        if !self.matches_device(device, key)
            || medium != device.medium_change_token()
            || Some(execution) != device.execution_guard()
            || device.guarded_handle_id() != Some(guarded_handle)
        {
            return Err(TapeError::ReadIntegrity("接管前介质状态已改变"));
        }
        Ok(Some(RecoveringAppend {
            session: self,
            witness: Witness {
                execution,
                guarded_handle,
                medium,
                vcr,
                seek: true,
            },
        }))
    }

    pub(crate) fn confirmed_eod(&self) -> Option<u64> {
        self.recovered_append.as_ref().map(|_| self.p1_write_head)
    }

    /// The caller must check the writer's FDB record in the original route.
    /// Seek to device EOD, never to a guessed block from a stale catalog.
    pub(crate) fn resume_confirmed<'a>(
        mut self,
        device: &'a dyn ScsiTransport,
        key: ReservationKey,
        confirmed_eod: u64,
    ) -> Result<LtfsVolume<'a>> {
        let witness = self
            .recovered_append
            .take()
            .ok_or(TapeError::ReadIntegrity("缺少卷尾追加证明"))?;
        if self.p1_write_head != confirmed_eod {
            return Err(TapeError::ReadIntegrity("FDB 卷尾与接管追加位置不符"));
        }
        if !witness.matches_lane(device) {
            return Err(TapeError::ReadIntegrity("连续追加的设备或介质已变化"));
        }
        let volume = self.resume_with_guard(device, key, true)?;
        if witness.seek {
            witness.verify(device)?;
            volume.drive.deferred_locate(1, None)?;
            volume.drive.deferred_position(1, confirmed_eod)?;
            witness.verify(device)?;
            crate::scsi::reservation::verify_holder_without_ua_retry(device, key)?;
        } else {
            // No intervening command that could change the head or position.
            volume.drive.deferred_position(1, confirmed_eod)?;
        }
        if !witness.matches_lane(device) {
            return Err(TapeError::ReadIntegrity("追加卷尾核验期间执行通道已改变"));
        }
        Ok(volume)
    }
}

impl RecoveringAppend {
    pub(crate) fn predecessor_records<'a>(
        &self,
        captured: &'a Takeover,
    ) -> Result<Option<&'a recovery::TakeoverRecords>> {
        if self.session.epoch != captured.epoch || self.head() != captured.head {
            return Ok(None); // reconciliation changed the mounted state
        }
        if self.witness.execution != captured.witness.execution
            || self.witness.guarded_handle != captured.witness.guarded_handle
            || self.witness.medium != captured.witness.medium
            || self.witness.vcr != captured.witness.vcr
            || self.session.reservation_guard != Some(captured.key)
            || !captured.records.matches(&self.session.mount_chain)
        {
            return Err(TapeError::ReadIntegrity(
                "接管前驱证据的介质、执行权或索引链不同",
            ));
        }
        Ok(Some(&captured.records))
    }

    pub(crate) fn head(&self) -> CommittedIndexConstruct {
        self.session.committed_construct
    }

    pub(crate) fn finish(
        self,
        device: &dyn ScsiTransport,
        key: ReservationKey,
        head: CommittedIndexConstruct,
        proof: &VerifiedDpIpHead,
    ) -> Result<VolumeSession> {
        let Self { session, witness } = self;
        // Both scans must have consumed precisely the same physical history.
        // In particular the latest delta's SHA alone cannot bind older XML.
        if session.identity != device.identity()
            || session.reservation_guard != Some(key)
            || session.committed_construct != head
            || session.p1_write_head != proof.dp_eod
            || session.last_ip.map(|(generation, _)| generation) != proof.ip_generation
            || session.mount_chain.len() != proof.predecessors.len()
            || session
                .mount_chain
                .iter()
                .zip(&proof.predecessors)
                .any(|(a, b)| {
                    b.volume_uuid != head.volume_uuid
                        || a.generation != b.generation
                        || a.location != b.location
                        || a.sha256 != b.sha256
                        || a.incremental != b.incremental
                })
        {
            return Err(TapeError::ReadIntegrity(
                "接管读写核验的物理索引、前驱或卷尾不一致",
            ));
        }
        witness.verify(device)?;
        // The bracketed read moved the tape. Only its newly verified endpoint
        // is eligible, and only for a subsequent independently checked EOD.
        Ok(VolumeSession {
            epoch: device
                .session_epoch()
                .ok_or(TapeError::ReadIntegrity("接管缺少设备状态代次"))?,
            recovered_append: Some(witness),
            ..session
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ltfs::mkltfs::{MkltfsOptions, mkltfs};
    use crate::scsi::onboarding_test_fixture::{
        Fault, FaultAction, SimCartridge, SimLibrary, SimTransport,
    };
    use crate::scsi::reservation::fence;

    fn mount(
        incremental: bool,
    ) -> (
        SimLibrary,
        SimTransport,
        ReservationKey,
        RecoveringAppend,
        VerifiedDpIpHead,
    ) {
        let library = SimLibrary::new(1, 1, 1);
        library
            .insert_cartridge(SimCartridge::blank("W00001L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("W00001L8", 0).unwrap();
        let device = library.drive(0);
        device.fixture_set_execution_guard(Some((4, 3)));
        mkltfs(&device, &MkltfsOptions::default()).unwrap();
        let key = ReservationKey::new(1, 4);
        fence(&device, key).unwrap();
        if incremental {
            let mut volume = LtfsVolume::mount(&device).unwrap();
            for name in ["/first", "/second"] {
                volume.append_bytes(name, b"original").unwrap();
                volume.commit_incremental().unwrap();
            }
        }
        let mut volume = LtfsVolume::mount(&device).unwrap();
        volume.set_reservation_guard(Some(key));
        let head = volume.committed_index_construct();
        let label = volume.label().clone();
        assert_eq!(head.incremental, incremental);
        let pending = volume
            .into_session()
            .unwrap()
            .begin_append_verification(&device, key, &label)
            .unwrap()
            .unwrap();
        let proof = recovery::verify_dp_ip_head_with_evidence(
            &TapeDrive::new(&device),
            &label,
            head,
            &RecoveryBudget::default(),
        )
        .unwrap();
        assert_eq!(
            read_label_only(&device).unwrap().to_xml().unwrap(),
            label.to_xml().unwrap()
        );
        (library, device, key, pending, proof)
    }

    #[test]
    fn bracketed_takeover_replays_each_predecessor_without_a_second_seek() {
        let (_lib, device, key, _, baseline) = mount(true);
        let (mut volume, mut captured) = Takeover::mount(&device, key).unwrap();
        volume.set_reservation_guard(Some(key));
        let label = volume.label().clone();
        let mut captured = captured.take().unwrap();
        let mut capture = volume
            .into_session()
            .unwrap()
            .begin_append_verification(&device, key, &label)
            .unwrap()
            .unwrap();
        let head = capture.head();
        let start = device.command_log().len();
        let records = capture.predecessor_records(&captured).unwrap().unwrap();
        let proof = recovery::verify_takeover_head(
            &TapeDrive::new(&device),
            &label,
            head,
            &RecoveryBudget::default(),
            Some(records),
        )
        .unwrap();
        assert_eq!(proof.predecessors, baseline.predecessors);
        assert_eq!(proof.dp_eod, baseline.dp_eod);
        let reused = device.command_log()[start..]
            .iter()
            .filter(|op| **op == 0x92)
            .count();
        let start = device.command_log().len();
        recovery::verify_dp_ip_head_with_evidence(
            &TapeDrive::new(&device),
            &label,
            head,
            &RecoveryBudget::default(),
        )
        .unwrap();
        let full = device.command_log()[start..]
            .iter()
            .filter(|op| **op == 0x92)
            .count();
        assert_eq!(full - reused, baseline.predecessors.len());
        // A matching head cannot authorize a different chain or holder.
        let before = device.command_log().len();
        capture.session.mount_chain[0].sha256[0] ^= 1;
        assert!(capture.predecessor_records(&captured).is_err());
        capture.session.mount_chain[0].sha256[0] ^= 1;
        let last = capture.session.mount_chain.pop().unwrap();
        assert!(capture.predecessor_records(&captured).is_err());
        capture.session.mount_chain.push(last);
        captured.key = ReservationKey::new(2, 4);
        assert!(capture.predecessor_records(&captured).is_err());
        captured.key = key;
        assert!(capture.predecessor_records(&captured).unwrap().is_some());
        assert_eq!(device.command_log().len(), before);
        captured.witness.execution.0 += 1;
        assert!(capture.predecessor_records(&captured).is_err());
        captured.epoch += 1;
        assert!(capture.predecessor_records(&captured).unwrap().is_none());
    }

    #[test]
    fn first_append_targets_actual_eod_without_index_reads() {
        for incremental in [false, true] {
            let (_library, device, key, pending, proof) = mount(incremental);
            let head = pending.head();
            let saved = pending.finish(&device, key, head, &proof).unwrap();
            assert_eq!(saved.confirmed_eod(), Some(proof.dp_eod));
            let begin = device.command_log().len();
            let mut volume = saved.resume_confirmed(&device, key, proof.dp_eod).unwrap();
            volume.append_bytes("/after", b"new").unwrap();
            volume.sync_batch().unwrap();
            let log = device.command_log();
            let commands = &log[begin..];
            assert_eq!(commands.iter().filter(|op| **op == 0x92).count(), 1);
            assert!(!commands.contains(&0x08));
            assert!(commands.contains(&0x0a));
            let check = LtfsVolume::mount(&device).unwrap();
            assert_eq!(check.index().generation, head.generation + 1);
            assert!(check.index().find_file("/after").is_some());
            if incremental {
                assert!(check.index().find_file("/first").is_some());
                assert!(check.index().find_file("/second").is_some());
            }
        }
    }

    #[test]
    fn confirmed_commit_reuses_position_and_verified_read_only_seeks_to_eod() {
        for read in [false, true] {
            let (_lib, device, key, pending, proof) = mount(false);
            let head = pending.head();
            let mut volume = pending
                .finish(&device, key, head, &proof)
                .unwrap()
                .resume_confirmed(&device, key, proof.dp_eod)
                .unwrap();
            volume.append_bytes("/before", b"first").unwrap();
            volume.sync_batch().unwrap();
            let eod = volume.confirm_drive_tail().unwrap();
            let mut session = volume.into_session().unwrap();
            assert_eq!(session.confirmed_eod(), Some(eod));
            if read {
                let before = device.session_epoch();
                TapeDrive::new(&device).locate(0, 2, true).unwrap();
                let medium = device.medium_change_token();
                let vcr = Mam::with_partition(&device, 0)
                    .read_vcr_deferred()
                    .unwrap()
                    .unwrap();
                assert!(!session.after_catalog_read(&device, before, key, &[0], medium));
                assert!(!session.after_catalog_read(&device, None, key, &vcr, medium));
                assert!(session.after_catalog_read(&device, before, key, &vcr, medium));
            }
            let start = device.command_log().len();
            let mut volume = session.resume_confirmed(&device, key, eod).unwrap();
            volume.append_bytes("/after", b"second").unwrap();
            volume.sync_batch().unwrap();
            let log = device.command_log();
            assert_eq!(
                log[start..].iter().filter(|op| **op == 0x92).count(),
                usize::from(read)
            );
            assert!(!log[start..].contains(&0x08));
            let check = LtfsVolume::mount(&device).unwrap();
            for (path, expected) in [("/before", "first"), ("/after", "second")] {
                let mut data = Vec::new();
                check.read_file_to_writer(path, &mut data).unwrap();
                assert_eq!(data, expected.as_bytes());
            }
        }
    }

    #[test]
    fn saved_volume_session_rejects_a_new_handle_even_with_matching_local_epoch() {
        let (library, device, key, pending, proof) = mount(false);
        let head = pending.head();
        let saved = pending.finish(&device, key, head, &proof).unwrap();
        let replacement = library.drive(0);
        replacement.fixture_set_execution_guard(device.execution_guard());
        // Reproduce equality of the two handle-local epochs; LOCATE to EOD
        // preserves the simulator's independent physical medium token.
        for _ in 0..device.session_epoch().unwrap() {
            TapeDrive::new(&replacement)
                .deferred_locate(1, None)
                .unwrap();
        }
        assert_eq!(replacement.session_epoch(), device.session_epoch());
        assert_eq!(
            replacement.medium_change_token(),
            device.medium_change_token()
        );
        assert!(!saved.matches_device(&replacement, key));
        assert!(saved.matches_device(&device, key));
    }

    #[test]
    fn shared_commit_refuses_end_bound_to_another_handle() {
        let (library, device, key, pending, proof) = mount(false);
        let head = pending.head();
        let mut volume = pending
            .finish(&device, key, head, &proof)
            .unwrap()
            .resume_confirmed(&device, key, proof.dp_eod)
            .unwrap();
        let replacement = library.drive(0);
        let witness = SharedBodyEnd {
            reservation: key,
            end_block: proof.dp_eod,
            session: device.session_epoch(),
            medium: device.medium_change_token(),
            execution: device.execution_guard(),
            guarded_handle: replacement.guarded_handle_id(),
        };
        let before = device.command_log().len();
        assert!(volume.commit_shared_records(witness).is_err());
        assert_eq!(device.command_log().len(), before);
    }

    #[test]
    fn independently_opened_handle_cannot_finish_original_recovery_lane() {
        let (library, device, key, pending, proof) = mount(false);
        let head = pending.head();
        let replacement = library.drive(0);
        replacement.fixture_set_execution_guard(device.execution_guard());
        assert_eq!(replacement.identity(), device.identity());
        assert_eq!(
            replacement.medium_change_token(),
            device.medium_change_token()
        );
        assert!(pending.finish(&replacement, key, head, &proof).is_err());
        assert!(replacement.command_log().is_empty());
    }

    #[test]
    fn mismatched_physical_chain_never_revalidates_a_writer() {
        for fault in 0..3 {
            let (_library, device, key, pending, mut proof) = mount(true);
            let head = pending.head();
            match fault {
                0 => proof.dp_eod += 1,
                1 => proof.predecessors[0].sha256[0] ^= 1,
                _ => proof.ip_generation = None,
            }
            assert!(pending.finish(&device, key, head, &proof).is_err());
        }
    }

    #[test]
    fn stale_or_uncertain_evidence_cannot_issue_a_write() {
        for fault in 0..7 {
            let (library, device, key, pending, proof) = mount(false);
            let head = pending.head();
            let mut saved = pending.finish(&device, key, head, &proof).unwrap();
            let mut eod = proof.dp_eod;
            match fault {
                0 => eod += 1,
                1 => device.fixture_set_execution_guard(Some((4, 99))),
                2 => {
                    library.with_cartridge_mut("W00001L8", |t| t.vcr += 1);
                }
                3 => {
                    saved.p1_write_head += 1;
                    eod += 1;
                }
                4 => device.inject(Fault {
                    opcode: 0x92,
                    after: 0,
                    remaining: 1,
                    action: FaultAction::CheckCondition {
                        sense_key: 6,
                        asc: 0x28,
                        ascq: 0,
                    },
                }),
                5 => TapeDrive::new(&device).locate(0, 2, true).unwrap(),
                _ => library.reset_drive(0),
            }
            let begin = device.command_log().len();
            assert!(
                saved.resume_confirmed(&device, key, eod).is_err(),
                "fault {fault}"
            );
            let log = device.command_log();
            assert!(
                !log[begin..]
                    .iter()
                    .any(|cmd| matches!(cmd, 0x0a | 0x10 | 0x8d))
            );
            if fault == 4 {
                assert_eq!(log[begin..].iter().filter(|c| **c == 0x92).count(), 1);
            }
        }
    }
}
