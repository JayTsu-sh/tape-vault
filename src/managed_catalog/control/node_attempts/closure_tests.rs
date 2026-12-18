use super::*;

use serde_json::json;

#[test]
fn closure_codec_keeps_original_scope_and_rejects_noncanonical_or_wrong_outcomes() {
    let namespace = Uuid::new_v4();
    let previous = ActiveIndexIdentity {
        volume_uuid: Uuid::new_v4(),
        generation: 2,
        location: crate::ltfs::index::IndexLocation {
            partition: 'b',
            start_block: 11,
        },
        sha256: [7; 32],
        incremental: false,
    };
    // Codec data, never presented as physical commit or absence evidence.
    let mut value = NodeMutationAttemptClosure {
        attempt: NodeMutationAttempt {
            id: Uuid::new_v4(),
            library: "CLOSURE-CODEC".into(),
            namespace,
            pool: Uuid::new_v4(),
            epoch: 1,
            operation: Uuid::new_v4(),
            logical_fingerprint: [5; 32],
            owner: 100,
            created_at_millis: 1_798_000_000_000,
            object: NodePlanObject::for_bytes("CLOSURE-CODEC", namespace, b"inert", 100).unwrap(),
            scan: Uuid::new_v4(),
            previous,
            pool_revision: 1,
            assignment_revision: 2,
            source_copy: None,
        },
        kind: NodeMutationAbsenceKind::Unchanged,
        current: previous,
        file_count: u64::MAX,
        closed_owner: 101,
        closed_at_millis: 1_798_000_000_001,
    };
    for kind in [
        NodeMutationAbsenceKind::Unchanged,
        NodeMutationAbsenceKind::Discarded,
    ] {
        value.kind = kind;
        value.current = if kind == NodeMutationAbsenceKind::Unchanged {
            previous
        } else {
            ActiveIndexIdentity {
                generation: 3,
                location: crate::ltfs::index::IndexLocation {
                    partition: 'b',
                    start_block: 15,
                },
                sha256: [8; 32],
                ..previous
            }
        };
        let bytes = encode(&value).unwrap();
        assert_eq!(decode(&bytes).unwrap(), value);
        for end in 0..bytes.len() {
            assert!(decode(&bytes[..end]).is_err());
        }
        let wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        for field in wire.as_object().unwrap().keys() {
            let mut bad = wire.clone();
            bad.as_object_mut().unwrap().remove(field);
            assert!(
                decode(bad.to_string().as_bytes()).is_err(),
                "missing {field}"
            );
        }
        for (field, bad) in [
            ("version", json!(0)),
            ("version", json!(2)),
            ("legacy", json!(true)),
            ("kind", json!("file-batch")),
            ("attempt", json!("!")),
            ("current", json!("!")),
            ("closed_owner", json!(99)),
            ("closed_at_millis", json!(1_797_999_999_999_u64)),
            ("closed_at_millis", json!(253_402_300_800_000_u64)),
        ] {
            let mut bad_wire = wire.clone();
            bad_wire[field] = bad;
            assert!(decode(bad_wire.to_string().as_bytes()).is_err(), "{field}");
        }
        let mut noncanonical = bytes.clone();
        noncanonical.push(b' ');
        assert!(decode(&noncanonical).is_err());
        let mut wrong = value.clone();
        wrong.kind = if kind == NodeMutationAbsenceKind::Unchanged {
            NodeMutationAbsenceKind::Discarded
        } else {
            NodeMutationAbsenceKind::Unchanged
        };
        assert!(encode(&wrong).is_err());
    }
    assert!(decode(&vec![b' '; 2 * MAX_RECORD + 1]).is_err());
    value.current.incremental = true;
    assert!(encode(&value).is_err());
    assert_ne!(
        key(
            namespace,
            previous.volume_uuid,
            previous.generation,
            value.attempt.id
        ),
        key(
            namespace,
            previous.volume_uuid,
            previous.generation + 1,
            value.attempt.id
        )
    );
}
