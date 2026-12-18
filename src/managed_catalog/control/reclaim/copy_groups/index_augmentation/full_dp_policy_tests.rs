use super::*;

#[test]
fn intent2_policy_is_required_canonical_and_old_private_intent1_is_not_migrated() {
    // Pure codec data, not a member/admission/capture capability.
    let volume = Uuid::new_v4();
    let source = IndexSourceIdentity::new(
        crate::ltfs::volume::CommittedIndexConstruct {
            volume_uuid: volume,
            generation: 1,
            location: crate::ltfs::index::IndexLocation {
                partition: 'b',
                start_block: 5,
            },
            sha256: [1; 32],
            incremental: false,
        },
        Vec::new(),
    )
    .unwrap();
    let mut previous = Vec::new();
    active_volume::encode_index(&mut previous, source.head().into());
    let group = Uuid::new_v4().to_string();
    let intent = Intent {
        version: 2,
        checkpoint_policy: GroupCheckpointPolicy::FullDp,
        parent: "a".repeat(64),
        group: group.clone(),
        batch: group,
        members: [2; 32],
        source: source.to_bytes(),
        destination: ReclaimDriveBinding {
            barcode: "POLICYL8".into(),
            volume,
            revision: 1,
            drive_serial: "SIM-POLICY".into(),
            address: 1,
            home: 2,
        },
        scan: Uuid::new_v4().to_string(),
        previous,
        previous_source: source.to_bytes(),
        previous_dp_eod: 8,
        additional_files: 0,
        payloads: Vec::new(),
        root: None,
    };
    let raw = native_bytes(&intent).unwrap();
    assert_eq!(decode_index_intent(&raw).unwrap(), intent);
    let canonical = serde_json::to_value(&intent).unwrap();
    assert_eq!(canonical["checkpoint_policy"], "full_dp");
    for mutation in 0..6 {
        let mut value = canonical.clone();
        match mutation {
            0 => {
                value["version"] = json!(1);
                value.as_object_mut().unwrap().remove("checkpoint_policy");
            }
            1 => {
                value.as_object_mut().unwrap().remove("checkpoint_policy");
            }
            2 => value["checkpoint_policy"] = json!("delta"),
            3 => value["version"] = json!(3),
            4 => value["checkpoint_policy"] = json!(true),
            _ => value["unexpected"] = json!(true),
        };
        assert!(
            decode_index_intent(&serde_json::to_vec(&value).unwrap()).is_err(),
            "policy mutation{mutation}"
        );
    }
    let data = ReclaimIndexIntent {
        intent,
        members: Vec::new(),
    };
    data.require_full_dp_checkpoint_policy().unwrap();
    data.require_full_dp_construct(source.head()).unwrap();
    let mut legacy = data.clone();
    legacy.intent.version = 1;
    assert!(legacy.require_full_dp_checkpoint_policy().is_err());
    assert_ne!(
        legacy.fingerprint().unwrap(),
        data.fingerprint().unwrap(),
        "policy/version is bound into attempt/Actual seal"
    );
}
