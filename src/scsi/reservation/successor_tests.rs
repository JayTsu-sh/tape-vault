use super::*;

#[test]
fn strict_decoder_rejects_duplicates_foreign_holder_and_unknown_type_or_scope() {
    let keys = |raw: &[u64]| {
        let mut bytes = 7u32.to_be_bytes().to_vec();
        bytes.extend_from_slice(&((raw.len() * 8) as u32).to_be_bytes());
        for k in raw {
            bytes.extend_from_slice(&k.to_be_bytes());
        }
        bytes
    };
    let mut holder = 7u32.to_be_bytes().to_vec();
    holder.extend_from_slice(&16u32.to_be_bytes());
    holder.extend_from_slice(&5u64.to_be_bytes());
    holder.extend_from_slice(&[0, 0, 0, 0, 0, 3, 0, 0]);
    assert!(decode_pair(&keys(&[5, 5]), &holder).is_err());
    assert!(decode_pair(&keys(&[6]), &holder).is_err());
    for kind in [1, 0x13, 0] {
        let mut bad = holder.clone();
        bad[21] = kind;
        assert!(decode_pair(&keys(&[5]), &bad).is_err());
    }
    assert!(decode_pair(&keys(&[5]), &holder).is_ok());
}

use crate::scsi::{device::ScsiResult, sense::SenseInfo};
use std::cell::Cell;

const OLD: ReservationKey = ReservationKey(0x4c01_0000_0000_0007);
const NEW: ReservationKey = ReservationKey(0x4c02_0000_0000_0008);

struct FixedPr {
    restarted: bool,
    issued: Cell<bool>,
    writes: Cell<usize>,
}

impl ScsiTransport for FixedPr {
    fn identity(&self) -> &str {
        "fixed-pr"
    }
    fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
        unreachable!()
    }
    fn execute_read(&self, command: &[u8], data: &mut [u8], timeout: u32) -> Result<ScsiResult> {
        assert_eq!(timeout, 30_000);
        assert_eq!(self.writes.get(), 0, "unexpected read after lost reply");
        let generation = if self.restarted { 8u32 } else { 7u32 };
        let body = match command[1] {
            0 if self.restarted => vec![OLD.0, NEW.0],
            0 => vec![OLD.0],
            1 => vec![OLD.0, 3 << 16],
            _ => panic!("unexpected PR IN"),
        };
        assert_eq!(command, cdb::persistent_reserve_in(command[1], 1024));
        let length = body.len() * 8;
        data[..4].copy_from_slice(&generation.to_be_bytes());
        data[4..8].copy_from_slice(&(length as u32).to_be_bytes());
        for (chunk, value) in data[8..].chunks_exact_mut(8).zip(body) {
            chunk.copy_from_slice(&value.to_be_bytes());
        }
        Ok(ScsiResult {
            status: 0,
            sense: SenseInfo::from_bytes(&[]),
            transferred: length + 8,
            duration_ms: 1,
        })
    }
    fn execute_write(&self, command: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
        assert!(!self.restarted && self.issued.get());
        assert_eq!(self.writes.replace(1), 0);
        assert_eq!(timeout, 30_000);
        assert_eq!(command, cdb::persistent_reserve_out(6, 0, 24));
        let mut expected = [0; 24];
        expected[8..16].copy_from_slice(&NEW.0.to_be_bytes());
        assert_eq!(data, expected);
        Err(TapeError::ScsiHost(7))
    }
}

struct Authority<'d> {
    wire: &'d FixedPr,
    binding: &'d SuccessorFenceBinding,
    saved: DeviceFenceCheckpoint,
}

impl sealed::Sealed for Authority<'_> {}
impl<'d> SuccessorFenceAuthority<'d> for Authority<'d> {
    fn transport(&self) -> &'d dyn ScsiTransport {
        self.wire
    }
    fn binding(&self) -> &SuccessorFenceBinding {
        self.binding
    }
    fn check_live(&mut self) -> Result<()> {
        Ok(())
    }
    fn checkpoint(&mut self) -> Result<DeviceFenceCheckpoint> {
        Ok(self.saved.clone())
    }
    fn issue(
        &mut self,
        plan: &PlannedPrOut,
        before: &CompletePrObservation,
    ) -> Result<IssuedPrOut> {
        assert!(!self.wire.restarted && self.saved.pending.is_none());
        let intent = IssuedPrOut {
            binding: self.binding.hash(),
            before_hash: before.hash(),
            plan: plan.clone(),
        };
        self.saved.pending = Some(intent.clone());
        self.wire.issued.set(true);
        Ok(intent)
    }
    fn record(&mut self, intent: &IssuedPrOut, observation: &PrStepObservation) -> Result<()> {
        assert_eq!(self.saved.pending.as_ref(), Some(intent));
        if self.wire.restarted {
            assert_eq!(observation.submission, Submission::ObservedOriginal);
            assert!(observation.allowed_after);
            self.saved.confirmed.push(ConfirmedStep {
                intent: self.saved.pending.take().unwrap(),
                after: observation.observed.clone().unwrap(),
            });
        } else {
            assert_eq!(observation.submission, Submission::Unknown);
            assert!(!observation.allowed_after && !observation.device_fenced);
        }
        Ok(())
    }
}

#[test]
fn lost_ack_is_unknown_and_restart_observes_original_without_out() {
    let binding = SuccessorFenceBinding {
        transition: [1; 32],
        attempt: [2; 32],
        device_intent: [3; 32],
        scope: [4; 32],
        lu: [5; 32],
        target: [6; 32],
        nexus: [7; 32],
        key: NEW,
        round: 8,
        original_keys: vec![OLD.0],
        original_nexus_key: None,
    };
    let saved = DeviceFenceCheckpoint {
        binding: binding.hash(),
        original_before: CompletePrObservation {
            generation: 7,
            keys: vec![OLD.0],
            holder: Some((OLD.0, 3)),
        },
        confirmed: vec![],
        pending: None,
    };
    let wire = |restarted| FixedPr {
        restarted,
        issued: Cell::new(false),
        writes: Cell::new(0),
    };
    let saved = {
        let first = wire(false);
        let mut authority = Authority {
            wire: &first,
            binding: &binding,
            saved,
        };
        assert!(
            matches!(advance_device(&mut authority).unwrap(),DeviceFenceProgress::RecoveryRequired {
            intent:Some(ref issued), observation:PrStepObservation { submission:Submission::Unknown,error:Some(TapeError::ScsiHost(7)),.. }, record_error:None
        } if Some(issued)==authority.saved.pending.as_ref())
        );
        assert_eq!(first.writes.get(), 1);
        authority.saved
    };
    let pending = saved.pending.clone().unwrap();
    let restarted = wire(true);
    let mut resumed = Authority {
        wire: &restarted,
        binding: &binding,
        saved,
    };
    assert!(
        matches!(observe_original(&mut resumed).unwrap(), DeviceFenceProgress::StepObserved { step:0,after } if after.keys==[OLD.0,NEW.0] && after.holder==Some((OLD.0,3)))
    );
    assert_eq!(restarted.writes.get(), 0);
    assert!(resumed.saved.pending.is_none());
    assert_eq!(resumed.saved.confirmed[0].intent, pending);
}
