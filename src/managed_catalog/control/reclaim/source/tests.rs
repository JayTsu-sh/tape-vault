use super::*;
use crate::ltfs::index::{Extent, FileNode, LtfsIndex, NodeMeta, Xattr};

#[test]
fn source_inventory_rejects_partial_history_unknown_fields_and_ambiguous_objects() {
    let mut header = LtfsIndex::empty(Uuid::new_v4(), "proof".into(), 'b');
    let current = IndexSourceScope::Current {
        dp_eod: 12,
        ip_generation: Some(2),
        history_depth: 1,
        history_truncated: false,
    };
    assert!(current_proof(current, &header).is_ok());
    assert!(current_proof(IndexSourceScope::Recorded, &header).is_err());
    assert!(
        current_proof(
            IndexSourceScope::Current {
                dp_eod: 12,
                ip_generation: Some(2),
                history_depth: 1,
                history_truncated: true
            },
            &header
        )
        .is_err()
    );
    header.unknown_elements.push("vendor-mystery".into());
    assert!(current_proof(current, &header).is_err());
    let mut node = FileNode {
        name: "file".into(),
        meta: NodeMeta {
            file_uid: 2,
            ..header.root.meta.clone()
        },
        ..Default::default()
    };
    let original = Object::capture(IndexEntry::File {
        path: "file".into(),
        node: node.clone(),
    })
    .unwrap();
    node.xattrs.push(Xattr {
        key: "private".into(),
        value: "must-preserve".into(),
        base64: false,
    });
    assert_ne!(
        Object::capture(IndexEntry::File {
            path: "file".into(),
            node: node.clone()
        })
        .unwrap()
        .sha256,
        original.sha256
    );
    node.open_for_write = Some(true);
    assert!(
        Object::capture(IndexEntry::File {
            path: "file".into(),
            node: node.clone()
        })
        .is_err()
    );
    node.open_for_write = None;
    node.symlink = Some("target".into());
    node.extents.push(Extent {
        partition: 'b',
        start_block: 10,
        byte_offset: 0,
        byte_count: 1,
        file_offset: 0,
    });
    assert!(
        Object::capture(IndexEntry::File {
            path: "file".into(),
            node
        })
        .is_err()
    );
}
