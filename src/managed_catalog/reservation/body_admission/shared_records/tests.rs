use super::*;
use crate::tape::commands::BATCH_RECORD_BYTES;
use std::io::Cursor;

fn member(template: &ActiveFileIntent, name: &str, bytes: &[u8]) -> ActiveFileIntent {
    ActiveFileIntent {
        name: name.as_bytes().to_vec(),
        file_id: Uuid::new_v4(),
        operation_id: Uuid::new_v4(),
        expected_size: bytes.len() as u64,
        expected_digest: ContentDigest::Sha256(Sha256::digest(bytes).into()),
        ..template.clone()
    }
}

#[test]
fn deferred_shared_record_codec_requires_its_own_immutable_version() {
    let (template, route, start) = super::super::tests::original();
    let bodies = [&[0x11][..], &[0x22][..]];
    let intents = [
        member(&template, "first", bodies[0]),
        member(&template, "second", bodies[1]),
    ];
    let plan = SharedRecordPlan::new(
        route,
        Uuid::new_v4(),
        &start,
        &intents,
        SharedTail::ZeroPadded,
    )
    .unwrap();
    let budget = plan.storage_bytes();
    let packed = PackedSharedRecords::fill(plan, bodies, budget).unwrap();
    let reservation = DeferredSharedReservation::new(&packed).unwrap();
    let encoded = reservation.encode();
    assert_eq!(
        DeferredSharedReservation::decode(&encoded)
            .unwrap()
            .encode(),
        encoded
    );
    assert!(PendingSharedRecords::decode(&encoded).is_err());
    assert!(DeferredSharedReservation::decode(&reservation.0.encode()).is_err());
    let mut damaged = encoded.clone();
    damaged[12] ^= 1;
    assert!(DeferredSharedReservation::decode(&damaged).is_err());
    let mut old_marker = encoded;
    old_marker[..4].copy_from_slice(b"SRR1");
    assert!(PendingSharedRecords::decode(&old_marker).is_err());
}

#[test]
fn shared_record_plan_rejects_incompatible_record_geometry() {
    let (template, route, mut start) = super::super::tests::original();
    let intent = member(&template, "small", &[0x11]);
    for block_size in [256 << 10, 1 << 20] {
        start.block_size = block_size;
        assert!(
            SharedRecordPlan::new(
                route,
                Uuid::new_v4(),
                &start,
                std::slice::from_ref(&intent),
                SharedTail::Short,
            )
            .is_err()
        );
    }
}

#[test]
fn shared_record_reader_fills_the_final_nonoverlapping_slices() {
    use std::cell::RefCell;

    struct Fragments<'a> {
        remaining: &'a [u8],
        writes: &'a RefCell<Vec<(usize, usize)>>,
    }
    impl Read for Fragments<'_> {
        fn read(&mut self, dest: &mut [u8]) -> std::io::Result<usize> {
            let size = dest.len().min(self.remaining.len()).min(4096);
            if size > 0 {
                self.writes
                    .borrow_mut()
                    .push((dest.as_ptr() as usize, size));
                dest[..size].copy_from_slice(&self.remaining[..size]);
                self.remaining = &self.remaining[size..];
            }
            Ok(size)
        }
    }

    let (template, route, start) = super::super::tests::original();
    let first = vec![0x11; BATCH_RECORD_BYTES - (100 << 10)];
    let second = vec![0x22; 150 << 10];
    let third = vec![0x33; 1];
    let bodies = [&first[..], &second[..], &third[..]];
    let intents = [
        member(&template, "first", &first),
        member(&template, "second", &second),
        member(&template, "third", &third),
    ];
    let plan = SharedRecordPlan::new(
        route,
        Uuid::new_v4(),
        &start,
        &intents,
        SharedTail::ZeroPadded,
    )
    .unwrap();
    let budget = plan.storage_bytes();
    let writes = RefCell::new(Vec::new());
    let packed = PackedSharedRecords::fill(
        plan,
        bodies.map(|remaining| Fragments {
            remaining,
            writes: &writes,
        }),
        budget,
    )
    .unwrap();
    let start_address = packed.records().next().unwrap().as_ptr() as usize;
    let mut supplied = 0;
    for (address, size) in writes.into_inner() {
        assert_eq!(address, start_address + supplied);
        supplied += size;
    }
    assert_eq!(supplied, first.len() + second.len() + third.len());
    assert_eq!(
        packed.records().map(<[u8]>::len).sum::<usize>(),
        2 * BATCH_RECORD_BYTES
    );
    assert!(
        packed.records().last().unwrap()[(50 << 10) + 1..]
            .iter()
            .all(|&byte| byte == 0)
    );
}

#[test]
fn shared_record_crosses_exact_hundred_and_fifty_kib_slices() {
    let (template, route, start) = super::super::tests::original();
    let left = vec![0x11; BATCH_RECORD_BYTES - (100 << 10)];
    let crossing = vec![0x22; 150 << 10];
    let right = vec![0x33; 1];
    let intents = [
        member(&template, "left", &left),
        member(&template, "crossing", &crossing),
        member(&template, "right", &right),
    ];
    let plan = SharedRecordPlan::new(
        route,
        Uuid::new_v4(),
        &start,
        &intents,
        SharedTail::ZeroPadded,
    )
    .unwrap();
    assert_eq!(plan.start_block(), start.block);
    assert_eq!(plan.end_block(), start.block + 2);
    assert_eq!(
        plan.members()[1].extents(),
        &[
            Extent {
                partition: start.partition,
                start_block: start.block,
                byte_offset: left.len() as u64,
                byte_count: 100 << 10,
                file_offset: 0
            },
            Extent {
                partition: start.partition,
                start_block: start.block + 1,
                byte_offset: 0,
                byte_count: 50 << 10,
                file_offset: 100 << 10
            },
        ]
    );
    let budget = crate::scsi::buffer::TransferBuffer::storage_bytes(2 * BATCH_RECORD_BYTES);
    let packed = PackedSharedRecords::fill(
        plan,
        [&left[..], &crossing[..], &right[..]].map(Cursor::new),
        budget,
    )
    .unwrap();
    let records: Vec<_> = packed.records().collect();
    assert_eq!(records.len(), 2);
    assert_eq!(&records[0][..left.len()], left);
    assert_eq!(&records[0][left.len()..], &crossing[..100 << 10]);
    assert_eq!(&records[1][..50 << 10], &crossing[100 << 10..]);
    assert_eq!(records[1][50 << 10], 0x33);
    assert!(records[1][(50 << 10) + 1..].iter().all(|byte| *byte == 0));
    assert_eq!(records[0].len(), BATCH_RECORD_BYTES);
    assert_eq!(records[1].len(), BATCH_RECORD_BYTES);
}

#[test]
fn shared_record_boundary_sizes_and_short_tail_respect_exact_budget() {
    let (template, route, start) = super::super::tests::original();
    let bodies: Vec<_> = [
        0,
        1,
        4 << 10,
        64 << 10,
        511 << 10,
        512 << 10,
        (512 << 10) + 1,
    ]
    .into_iter()
    .enumerate()
    .map(|(n, size)| vec![n as u8 + 1; size])
    .collect();
    let intents: Vec<_> = bodies
        .iter()
        .enumerate()
        .map(|(n, bytes)| member(&template, &format!("f-{n}"), bytes))
        .collect();
    let plan =
        SharedRecordPlan::new(route, Uuid::new_v4(), &start, &intents, SharedTail::Short).unwrap();
    assert!(plan.members()[0].extents().is_empty());
    let expected_bytes: usize = bodies.iter().map(Vec::len).sum();
    let expected_records = expected_bytes.div_ceil(BATCH_RECORD_BYTES);
    assert_eq!(
        plan.end_block() - plan.start_block(),
        expected_records as u64
    );
    let budget = plan.storage_bytes();
    assert!(
        PackedSharedRecords::fill(
            plan.clone(),
            bodies.iter().map(|bytes| Cursor::new(bytes.as_slice())),
            budget - 1
        )
        .is_err()
    );
    let packed = PackedSharedRecords::fill(
        plan,
        bodies.iter().map(|bytes| Cursor::new(bytes.as_slice())),
        budget,
    )
    .unwrap();
    assert_eq!(packed.records().count(), expected_records);
    assert_eq!(
        packed.records().last().unwrap().len(),
        expected_bytes % BATCH_RECORD_BYTES
    );
    // The fixture may concatenate its expectation; the implementation writes
    // each source directly into its final non-overlapping range.
    assert_eq!(
        packed.records().flatten().copied().collect::<Vec<_>>(),
        bodies.concat()
    );
    let zero = [member(&template, "zero", &[])];
    let empty = SharedRecordPlan::new(route, Uuid::new_v4(), &start, &zero, SharedTail::ZeroPadded)
        .unwrap();
    assert_eq!(empty.start_block(), empty.end_block());
    assert_eq!(empty.storage_bytes(), 0);
    assert_eq!(
        PackedSharedRecords::fill(empty, [Cursor::new(&[][..])], 0)
            .unwrap()
            .records()
            .count(),
        0
    );
}

#[test]
fn shared_record_group_rejects_mismatched_scope_body_and_old_group_proof() {
    let (template, route, start) = super::super::tests::original();
    let left = vec![0x60; BATCH_RECORD_BYTES - 100];
    let right = vec![0x70; 150];
    let mut intents = [
        member(&template, "left", &left),
        member(&template, "right", &right),
    ];
    let group = Uuid::new_v4();
    let plan =
        SharedRecordPlan::new(route, group, &start, &intents, SharedTail::ZeroPadded).unwrap();
    let budget = plan.storage_bytes();
    for other in [
        ActiveFileIntent {
            pool_id: Some(Uuid::new_v4()),
            ..intents[1].clone()
        },
        ActiveFileIntent {
            owner_epoch: template.owner_epoch + 1,
            ..intents[1].clone()
        },
        ActiveFileIntent {
            volume_id: Uuid::new_v4(),
            ..intents[1].clone()
        },
        ActiveFileIntent {
            file_id: intents[0].file_id,
            ..intents[1].clone()
        },
        ActiveFileIntent {
            name: intents[0].name.clone(),
            ..intents[1].clone()
        },
        ActiveFileIntent {
            expected_version: Some(1),
            ..intents[1].clone()
        },
    ] {
        assert!(
            SharedRecordPlan::new(
                route,
                group,
                &start,
                &[intents[0].clone(), other],
                SharedTail::ZeroPadded
            )
            .is_err()
        );
    }
    let other = vec![0x71; right.len()];
    for wrong in [&right[..right.len() - 1], &other[..], &[][..]] {
        assert!(
            PackedSharedRecords::fill(plan.clone(), [&left[..], wrong].map(Cursor::new), budget)
                .is_err()
        );
    }
    let oversized = vec![0x70; right.len() + 1];
    assert!(
        PackedSharedRecords::fill(
            plan.clone(),
            [&left[..], &oversized[..]].map(Cursor::new),
            budget
        )
        .is_err()
    );
    assert!(PackedSharedRecords::fill(plan.clone(), [Cursor::new(&left[..])], budget).is_err());
    assert!(
        PackedSharedRecords::fill(
            plan.clone(),
            [&left[..], &right[..], &[][..]].map(Cursor::new),
            budget
        )
        .is_err()
    );
    let packed = PackedSharedRecords::fill(
        plan.clone(),
        [&left[..], &right[..]].map(Cursor::new),
        budget,
    )
    .unwrap();
    let plan_bytes = plan.encode();
    let reconstructed = SharedRecordPlan::decode(&plan_bytes).unwrap();
    assert_eq!(reconstructed.encode(), plan_bytes);
    assert_eq!(
        reconstructed.members()[1].extents(),
        plan.members()[1].extents()
    );
    assert_eq!(
        reconstructed.members()[1].intent(),
        plan.members()[1].intent()
    );
    let mut bad_version = plan_bytes.clone();
    bad_version[3] ^= 1;
    assert!(SharedRecordPlan::decode(&bad_version).is_err());
    assert!(SharedRecordPlan::decode(&plan_bytes[..plan_bytes.len() - 1]).is_err());
    let mut wrong = plan_bytes;
    wrong[200] ^= 1;
    assert!(SharedRecordPlan::decode(&wrong).is_err());
    let proof = packed.record_proof();
    let encoded = proof.encode();
    let decoded = SharedRecordProof::decode(&reconstructed, &encoded).unwrap();
    assert_eq!(proof, decoded);
    assert_eq!(
        decoded
            .verify_prefix(&plan, packed.records().take(1))
            .unwrap(),
        plan.start_block() + 1
    );
    assert_eq!(
        decoded.verify_prefix(&plan, packed.records()).unwrap(),
        plan.end_block()
    );
    assert!(SharedRecordProof::decode(&plan, &encoded[..encoded.len() - 1]).is_err());
    let mut corrupt = encoded;
    corrupt[42] ^= 1;
    assert!(SharedRecordProof::decode(&plan, &corrupt).is_err());
    let mut damaged = packed.records().next().unwrap().to_vec();
    damaged[BATCH_RECORD_BYTES - 1] ^= 1;
    assert!(decoded.verify_prefix(&plan, [&damaged[..]]).is_err());
    let other_group = SharedRecordPlan::new(
        route,
        Uuid::new_v4(),
        &start,
        &intents,
        SharedTail::ZeroPadded,
    )
    .unwrap();
    assert!(
        decoded
            .verify_prefix(&other_group, packed.records())
            .is_err()
    );
    let short = SharedRecordPlan::new(route, group, &start, &intents, SharedTail::Short).unwrap();
    assert!(decoded.verify_prefix(&short, packed.records()).is_err());
    intents.reverse();
    let reordered =
        SharedRecordPlan::new(route, group, &start, &intents, SharedTail::ZeroPadded).unwrap();
    assert!(decoded.verify_prefix(&reordered, packed.records()).is_err());
}

#[tokio::test]
async fn shared_records_simulated_tape_readback_and_range_clip_exclude_neighbors() {
    use crate::daemon::media_read::range::{RangeRequest, RangeWriter, pipe};
    use crate::ltfs::{
        index::{FileNode, LtfsIndex, XATTR_SHA256},
        mkltfs::{MkltfsOptions, mkltfs},
        volume::{LtfsVolume, read_extent_plan_to_writer},
    };
    use crate::scsi::onboarding_test_fixture::{SimCartridge, SimLibrary};
    use crate::scsi::reservation::fence;
    use crate::tape::commands::TapeDrive;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Semaphore;

    for tail in [SharedTail::Short, SharedTail::ZeroPadded] {
        let (mut template, route, original_start) = super::super::tests::original();
        let library = SimLibrary::new(1, 2, 1);
        library
            .insert_cartridge(SimCartridge::blank("SHARE1L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("SHARE1L8", 0).unwrap();
        let device = library.drive(0);
        let volume_uuid = mkltfs(&device, &MkltfsOptions::default()).unwrap();
        fence(&device, original_start.reservation).unwrap();
        let mut volume = LtfsVolume::mount(&device).unwrap();
        volume.set_reservation_guard(Some(original_start.reservation));
        let start = volume.body_append_start().unwrap();
        let label = volume.label().clone();
        let mut index = volume.index().clone();
        template.volume_id = volume_uuid;
        template.volume_generation = start.index.generation + 1;
        let left = vec![0x11; BATCH_RECORD_BYTES - (100 << 10)];
        let crossing = [vec![0x22; 100 << 10], vec![0x44; 50 << 10]].concat();
        let right = vec![0x33; 99];
        let bodies = [&left[..], &crossing[..], &right[..]];
        let requests = [
            member(&template, "left", &left),
            member(&template, "crossing", &crossing),
            member(&template, "right", &right),
        ];
        let plan = SharedRecordPlan::new(route, Uuid::new_v4(), &start, &requests, tail).unwrap();
        let budget = plan.storage_bytes();
        let packed = PackedSharedRecords::fill(plan, bodies.map(Cursor::new), budget).unwrap();
        let plan = packed.plan();
        let tape = TapeDrive::new(&device);
        // Test-only raw simulator writes. The production volume writer is
        // deliberately not connected to the unpersisted shared plan.
        tape.locate(1, plan.start_block(), true).unwrap();
        for record in packed.records() {
            assert_eq!(tape.write_block(record).unwrap(), record.len());
        }
        tape.write_filemark(0).unwrap();
        tape.locate_eod(1).unwrap();
        tape.require_exact_position(1, plan.end_block()).unwrap();
        tape.locate(1, plan.start_block(), true).unwrap();
        let mut observations = Vec::new();
        for _ in plan.start_block()..plan.end_block() {
            let mut record = vec![0; BATCH_RECORD_BYTES];
            let len = tape.read_block(&mut record).unwrap();
            record.truncate(len);
            observations.push(record);
        }
        assert_eq!(
            packed
                .record_proof()
                .verify_prefix(plan, observations.iter().map(Vec::as_slice))
                .unwrap(),
            plan.end_block()
        );
        for (at, member) in plan.members().iter().enumerate() {
            let mut meta = index.root.meta.clone();
            meta.file_uid = (at + 2) as u64;
            let mut node = FileNode {
                name: String::from_utf8(member.intent().name.clone()).unwrap(),
                length: member.intent().expected_size,
                meta,
                extents: member.extents().to_vec(),
                ..Default::default()
            };
            let ContentDigest::Sha256(digest) = member.intent().expected_digest else {
                unreachable!()
            };
            let hex = digest
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
            node.set_xattr(XATTR_SHA256, &hex);
            index.root.files.push(node);
            index.highest_file_uid = (at + 2) as u64;
        }
        // Existing LTFS XML codec must preserve the shared record byteoffset
        // and fileoffset geometry; independent reader consumes that view.
        let parsed = LtfsIndex::parse(&index.to_xml().unwrap()).unwrap();
        for (name, expected) in ["left", "crossing", "right"].into_iter().zip(bodies) {
            let node = parsed.find_file(name).unwrap();
            let mut read = Vec::new();
            read_extent_plan_to_writer(
                &device,
                &label,
                name,
                node.length,
                node.extents.iter().cloned().map(Ok),
                &mut read,
            )
            .unwrap();
            assert_eq!(read, expected);
            assert_eq!(
                Sha256::digest(&read).as_slice(),
                Sha256::digest(expected).as_slice()
            );
        }
        let node = parsed.find_file("crossing").unwrap();
        let request = RangeRequest {
            file: requests[1].file_id,
            version: 1,
            start: (100 << 10) - 1,
            end: (100 << 10) + 1,
        };
        let checksums = RangeChecksums {
            first_offset: 0,
            digests: vec![Sha256::digest(&crossing).into()],
        };
        let permit = Arc::new(Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap());
        let (output, mut receiver) = pipe(permit, Duration::from_secs(5));
        let range = RangeWriter::stream(request, checksums, node.length, &output, |writer| {
            read_extent_plan_to_writer(
                &device,
                &label,
                "crossing",
                node.length,
                node.extents.iter().cloned().map(Ok),
                writer,
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(range.as_ref(), &[0x22, 0x44]);
        assert!(receiver.try_recv().is_err());
        // Removing the first index reference must not change the physical
        // byte intervals of the remaining files.
        let mut removed = parsed.clone();
        removed.root.files.retain(|file| file.name != "left");
        assert_eq!(removed.find_file("crossing"), parsed.find_file("crossing"));
        assert_eq!(removed.find_file("right"), parsed.find_file("right"));
        // A missing physical record blocks every file referencing it. This
        // simulated corruption leaves the second record intact, so the file
        // whose range starts there still has an independently valid body.
        use crate::scsi::onboarding_test_fixture::LogicalObject;
        assert!(library.with_cartridge_mut("SHARE1L8", |cartridge| {
            cartridge.partitions[1].objects[plan.start_block() as usize] = LogicalObject::Filemark;
        }));
        for name in ["left", "crossing"] {
            let node = parsed.find_file(name).unwrap();
            let mut output = Vec::new();
            assert!(
                read_extent_plan_to_writer(
                    &device,
                    &label,
                    name,
                    node.length,
                    node.extents.iter().cloned().map(Ok),
                    &mut output,
                )
                .is_err()
            );
            assert!(output.is_empty());
        }
        let node = parsed.find_file("right").unwrap();
        let mut output = Vec::new();
        read_extent_plan_to_writer(
            &device,
            &label,
            "right",
            node.length,
            node.extents.iter().cloned().map(Ok),
            &mut output,
        )
        .unwrap();
        assert_eq!(output, right);
    }
}

#[test]
fn interrupted_shared_record_write_keeps_only_observed_contiguous_prefix() {
    use crate::ltfs::{
        mkltfs::{MkltfsOptions, mkltfs},
        volume::LtfsVolume,
    };
    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction, SimCartridge, SimLibrary};
    use crate::scsi::{cdb::opcode, reservation::fence};
    use crate::tape::commands::TapeDrive;
    let (mut template, route, original_start) = super::super::tests::original();
    let library = SimLibrary::new(1, 2, 1);
    library
        .insert_cartridge(SimCartridge::blank("SHARE2L8", 8 << 30), 0)
        .unwrap();
    library.load_into_drive("SHARE2L8", 0).unwrap();
    let device = library.drive(0);
    template.volume_id = mkltfs(&device, &MkltfsOptions::default()).unwrap();
    fence(&device, original_start.reservation).unwrap();
    let mut volume = LtfsVolume::mount(&device).unwrap();
    volume.set_reservation_guard(Some(original_start.reservation));
    let start = volume.body_append_start().unwrap();
    template.volume_generation = start.index.generation + 1;
    let left = vec![0x11; BATCH_RECORD_BYTES - (100 << 10)];
    let right = vec![0x22; 150 << 10];
    let requests = [
        member(&template, "left", &left),
        member(&template, "crossing", &right),
    ];
    let plan = SharedRecordPlan::new(
        route,
        Uuid::new_v4(),
        &start,
        &requests,
        SharedTail::ZeroPadded,
    )
    .unwrap();
    let budget = plan.storage_bytes();
    let packed =
        PackedSharedRecords::fill(plan, [&left[..], &right[..]].map(Cursor::new), budget).unwrap();
    let plan = packed.plan();
    let tape = TapeDrive::new(&device);
    tape.locate(1, plan.start_block(), true).unwrap();
    device.inject(Fault {
        opcode: opcode::WRITE_6,
        action: FaultAction::HostError(3),
        after: 1,
        remaining: 1,
    });
    let mut records = packed.records();
    let commands = device.command_log().len();
    assert_eq!(
        tape.write_block(records.next().unwrap()).unwrap(),
        BATCH_RECORD_BYTES
    );
    assert!(tape.write_block(records.next().unwrap()).is_err());
    assert_eq!(
        device.command_log()[commands..]
            .iter()
            .filter(|&&op| op == opcode::WRITE_6)
            .count(),
        2
    );
    // The controlled simulator read-only observation verifies exactly one
    // physical record after the interruption, without inferring durability,
    // replay permission or completion of either group member.
    tape.locate_eod(1).unwrap();
    tape.require_exact_position(1, plan.start_block() + 1)
        .unwrap();
    tape.locate(1, plan.start_block(), true).unwrap();
    let mut observed = vec![0; BATCH_RECORD_BYTES];
    let size = tape.read_block(&mut observed).unwrap();
    assert_eq!(size, BATCH_RECORD_BYTES);
    let proof = SharedRecordProof::decode(plan, &packed.record_proof().encode()).unwrap();
    assert_eq!(
        proof.verify_prefix(plan, [&observed[..]]).unwrap(),
        plan.start_block() + 1
    );
    assert_ne!(plan.start_block() + 1, plan.end_block());
    assert_eq!(
        device.command_log()[commands..]
            .iter()
            .filter(|&&op| op == opcode::WRITE_6)
            .count(),
        2
    );
}
