use super::*;
use crate::ltfs::index::{DirectoryNode, Extent, FileNode, Xattr};

fn attr() -> Xattr {
    Xattr {
        key: "user.binary".into(),
        value: "AP9B".into(),
        base64: true,
    }
}

#[test]
fn node_metadata_rejects_changed_attributes_type_and_ee_alias_as_a_native_link() {
    let header = crate::ltfs::index::LtfsIndex::empty(Uuid::new_v4(), "proof".into(), 'b');
    let original = IndexEntry::Directory {
        path: "".into(),
        node: DirectoryNode {
            name: "".into(),
            meta: header.root.meta.clone(),
            xattrs: vec![attr()],
            ..Default::default()
        },
    };
    let IndexEntry::Directory { node, .. } = &original else {
        unreachable!()
    };
    for bad in [
        DirectoryNode {
            meta: crate::ltfs::index::NodeMeta {
                readonly: !node.meta.readonly,
                ..node.meta.clone()
            },
            ..node.clone()
        },
        DirectoryNode {
            xattrs: vec![],
            ..node.clone()
        },
        DirectoryNode {
            xattrs: vec![Xattr {
                base64: false,
                ..attr()
            }],
            ..node.clone()
        },
        DirectoryNode {
            meta: crate::ltfs::index::NodeMeta {
                backup_time: "invalid\0time".into(),
                ..node.meta.clone()
            },
            ..node.clone()
        },
    ] {
        assert!(
            require_metadata(
                &original,
                &IndexEntry::Directory {
                    path: "".into(),
                    node: bad
                }
            )
            .is_err()
        );
    }
    let native = IndexEntry::File {
        path: "link".into(),
        node: FileNode {
            name: "link".into(),
            meta: header.root.meta.clone(),
            symlink: Some(".LTFSEE_DATA/missing".into()),
            xattrs: vec![link_kind::native_marker(), attr()],
            ..Default::default()
        },
    };
    assert!(
        require_metadata(&native, &native).is_ok(),
        "显式原生链接不转换成EE别名"
    );
    assert!(require_metadata(&original, &native).is_err());
    let IndexEntry::File { node, .. } = &native else {
        unreachable!()
    };
    for bad in [
        FileNode {
            xattrs: vec![attr()],
            ..node.clone()
        },
        FileNode {
            symlink: Some("changed".into()),
            ..node.clone()
        },
        FileNode {
            symlink: None,
            ..node.clone()
        },
        FileNode {
            extents: vec![Extent {
                partition: 'b',
                start_block: 10,
                byte_count: 1,
                byte_offset: 0,
                file_offset: 0,
            }],
            ..node.clone()
        },
        FileNode {
            open_for_write: Some(true),
            ..node.clone()
        },
        FileNode {
            length: 1,
            ..node.clone()
        },
    ] {
        assert!(
            require_metadata(
                &native,
                &IndexEntry::File {
                    path: "link".into(),
                    node: bad
                }
            )
            .is_err()
        );
    }
}

#[test]
fn relocated_ee_directory_normalizes_only_its_location_ownership_marker() {
    let meta = crate::ltfs::index::LtfsIndex::empty(Uuid::new_v4(), "reclaim-test".into(), 'b')
        .root
        .meta;
    let mut source = IndexEntry::Directory {
        path: ee_internal::DIRECTORY.into(),
        node: DirectoryNode {
            name: ee_internal::DIRECTORY.into(),
            meta: crate::ltfs::index::NodeMeta {
                file_uid: 9,
                readonly: true,
                ..meta.clone()
            },
            xattrs: ee_internal::stamp(&[attr()]).unwrap(),
            ..Default::default()
        },
    };
    for destination in [
        "archive/old-data",
        "/archive/old-data",
        ".LTFSEE_DATA",
        "/.LTFSEE_DATA",
    ] {
        let relocated = relocation_source(&source, destination).unwrap();
        let actual = relocated.reclaimed_metadata_node(destination, 20).unwrap();
        require_metadata(&source, &actual).unwrap();
        let IndexEntry::Directory { node, .. } = &actual else {
            panic!("directory")
        };
        assert_eq!(
            node.xattrs
                .iter()
                .filter(|a| a.key != ee_internal::MARKER)
                .cloned()
                .collect::<Vec<_>>(),
            vec![attr()]
        );
        assert_eq!(
            ee_internal::declared(&node.xattrs).unwrap(),
            destination.trim_start_matches('/') == ee_internal::DIRECTORY
        );
        let mut wrong = actual.clone();
        let IndexEntry::Directory { node, .. } = &mut wrong else {
            unreachable!()
        };
        node.xattrs.retain(|a| a.key != "user.binary");
        assert!(
            require_metadata(&source, &wrong).is_err(),
            "用户属性不能因内部标记规范化被丢失"
        );
    }
    let IndexEntry::Directory { path, .. } = &mut source else {
        unreachable!()
    };
    *path = "other/.LTFSEE_DATA".into();
    assert!(
        relocation_source(&source, "archive/old-data").is_err(),
        "原始错误位置标记不能借迁移洗白"
    );
    let root = IndexEntry::Directory {
        path: "".into(),
        node: DirectoryNode {
            meta: crate::ltfs::index::NodeMeta {
                file_uid: 1,
                ..meta
            },
            xattrs: vec![attr()],
            ..Default::default()
        },
    };
    let relocated = relocation_source(&root, ".LTFSEE_DATA").unwrap();
    let actual = relocated
        .reclaimed_metadata_node(".LTFSEE_DATA", 21)
        .unwrap();
    require_metadata(&root, &actual).unwrap();
}
