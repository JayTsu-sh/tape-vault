use super::*;
use serde_json::json;

#[test]
fn publication_result_codec_is_strict_and_preserves_original_attempt_identity() {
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
    // Metadata codec fixture only, never used as device S4 evidence.
    let value = NodeMutationPublication {
        attempt: NodeMutationAttempt {
            id: Uuid::new_v4(),
            library: "PUBLISH-CODEC".into(),
            namespace,
            pool: Uuid::new_v4(),
            epoch: 1,
            operation: Uuid::new_v4(),
            logical_fingerprint: [5; 32],
            owner: 100,
            created_at_millis: 1_798_000_000_000,
            object: NodePlanObject::for_bytes("PUBLISH-CODEC", namespace, b"inert", 100).unwrap(),
            scan: Uuid::new_v4(),
            previous,
            pool_revision: 1,
            assignment_revision: 1,
            source_copy: None,
        },
        current: ActiveIndexIdentity {
            generation: 3,
            location: crate::ltfs::index::IndexLocation {
                partition: 'b',
                start_block: 15,
            },
            sha256: [8; 32],
            ..previous
        },
        node: Uuid::new_v4(),
        version: u64::MAX,
        attributes: [3; 32],
        parent_version: 2,
        parent_attributes: [4; 32],
        copy: None,
        owner: 101,
        completed_at_millis: 1_798_000_000_001,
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
        ("kind", json!("file")),
        ("node", json!(Uuid::nil().to_string())),
        ("node_version", json!(0)),
        ("parent_version", json!(0)),
        ("owner", json!(99)),
        ("completed_at_millis", json!(1_797_999_999_999_u64)),
        ("attempt", json!("!")),
        ("current", json!("!")),
        ("legacy", json!(true)),
    ] {
        let mut bad_wire = wire.clone();
        bad_wire[field] = bad;
        assert!(decode(bad_wire.to_string().as_bytes()).is_err(), "{field}");
    }
    let mut bad = bytes.clone();
    bad.push(b' ');
    assert!(decode(&bad).is_err());
    assert_ne!(digest(&bad), digest(&bytes));

    let mut file = value.clone();
    file.version = 3;
    file.attempt.source_copy = Some((
        Uuid::new_v4(),
        PhysicalCopy {
            version: 2,
            origin: CopyOrigin::FileRequest { request_epoch: 7 },
            volume_id: previous.volume_uuid,
            volume_generation: previous.generation,
            volume_scan_id: file.attempt.scan,
            ltfs_file_uid: 19,
            size: 123,
            content_digest: ContentDigest::Sha256([9; 32]),
            media: Some(MediaProvenance {
                version: (55, 6),
                logical_file_uid: 19,
                physical_path: "body".into(),
                ee_alias: false,
                native_symlink: false,
            }),
        },
    ));
    file.copy = projected_copy(&file.attempt, file.node, file.version, file.current).unwrap();
    let bytes = encode(&file).unwrap();
    assert_eq!(decode(&bytes).unwrap(), file);
    assert_eq!(
        file.physical_copy().unwrap().1.origin,
        CopyOrigin::FileRequest { request_epoch: 7 }
    );
    assert_eq!(
        file.physical_copy()
            .unwrap()
            .1
            .media
            .as_ref()
            .unwrap()
            .version,
        (55, 6)
    );
    assert!(!file.is_directory());
    for field in [
        "origin",
        "uid",
        "size",
        "digest",
        "generation",
        "media",
        "id",
    ] {
        let mut bad = file.clone();
        let (id, copy) = bad.copy.as_mut().unwrap();
        match field {
            "origin" => copy.origin = CopyOrigin::FileRequest { request_epoch: 1 },
            "uid" => copy.ltfs_file_uid += 1,
            "size" => copy.size += 1,
            "digest" => copy.content_digest = ContentDigest::Unknown,
            "generation" => copy.volume_generation += 1,
            "media" => copy.media.as_mut().unwrap().version = (100, 1),
            "id" => *id = Uuid::new_v4(),
            _ => unreachable!(),
        }
        assert!(encode(&bad).is_err(), "changed {field}");
    }
    let mut old_directory = wire;
    old_directory.as_object_mut().unwrap().remove("copy");
    assert!(decode(old_directory.to_string().as_bytes()).is_err());

    let mut link = value;
    link.version = 1;
    link.copy = Some((
        copy_id(&link.attempt, link.node),
        PhysicalCopy {
            version: 1,
            origin: CopyOrigin::NodeLink {
                management_epoch: link.attempt.epoch,
                operation: link.attempt.operation,
            },
            volume_id: link.current.volume_uuid,
            volume_generation: link.current.generation,
            volume_scan_id: link.attempt.scan,
            ltfs_file_uid: 31,
            size: 0,
            content_digest: ContentDigest::Unknown,
            media: Some(MediaProvenance {
                version: (0, 0),
                logical_file_uid: 31,
                physical_path: "new-link".into(),
                ee_alias: false,
                native_symlink: true,
            }),
        },
    ));
    assert_eq!(decode(&encode(&link).unwrap()).unwrap(), link);
    for field in [
        "version",
        "origin",
        "generation",
        "operation",
        "id",
        "media",
    ] {
        let mut bad = link.clone();
        let (id, copy) = bad.copy.as_mut().unwrap();
        match field {
            "version" => {
                copy.version += 1;
                bad.version += 1;
            }
            "origin" => {
                copy.origin = CopyOrigin::FileRequest {
                    request_epoch: bad.attempt.epoch,
                }
            }
            "generation" => copy.volume_generation = bad.attempt.previous.generation,
            "operation" => {
                copy.origin = CopyOrigin::NodeLink {
                    management_epoch: bad.attempt.epoch,
                    operation: Uuid::new_v4(),
                }
            }
            "id" => *id = Uuid::new_v4(),
            "media" => copy.media.as_mut().unwrap().version = (1, 1),
            _ => unreachable!(),
        }
        assert!(encode(&bad).is_err(), "new link {field}");
    }
}
