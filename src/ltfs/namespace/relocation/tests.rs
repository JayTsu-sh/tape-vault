use super::*;
use crate::ltfs::index::{Extent, IndexEntry};

fn meta(uid: u64) -> NodeMeta {
    NodeMeta {
        file_uid: uid,
        readonly: true,
        creation_time: "2020-01-02T03:04:05.000000001Z".into(),
        change_time: "2021-02-03T04:05:06.000000002Z".into(),
        modify_time: "2022-03-04T05:06:07.000000003Z".into(),
        access_time: "2023-04-05T06:07:08.000000004Z".into(),
        backup_time: "2024-05-06T07:08:09.000000005Z".into(),
    }
}
fn xattrs() -> Vec<Xattr> {
    vec![
        Xattr {
            key: "user.label".into(),
            value: "原始属性".into(),
            base64: false,
        },
        Xattr {
            key: "user.binary".into(),
            value: "AP9B".into(),
            base64: true,
        },
    ]
}
fn directory() -> IndexEntry {
    IndexEntry::Directory {
        path: "source".into(),
        node: DirectoryNode {
            name: "source".into(),
            meta: meta(900),
            xattrs: xattrs(),
            ..Default::default()
        },
    }
}
fn link() -> IndexEntry {
    IndexEntry::File {
        path: "source-link".into(),
        node: FileNode {
            name: "source-link".into(),
            meta: meta(901),
            xattrs: xattrs(),
            symlink: Some("../missing".into()),
            open_for_write: Some(false),
            ..Default::default()
        },
    }
}
fn index() -> LtfsIndex {
    let mut index = LtfsIndex::empty(uuid::Uuid::new_v4(), "test".into(), 'b');
    index.create_directory("/kept").unwrap();
    index.root.subdirs[0].files.push(FileNode {
        name: "body".into(),
        meta: NodeMeta {
            file_uid: 3,
            ..Default::default()
        },
        length: 4,
        extents: vec![Extent {
            partition: 'b',
            start_block: 100,
            byte_count: 4,
            byte_offset: 0,
            file_offset: 0,
        }],
        ..Default::default()
    });
    index.root.files.push(FileNode {
        name: "link".into(),
        meta: NodeMeta {
            file_uid: 4,
            ..Default::default()
        },
        symlink: Some("../missing".into()),
        ..Default::default()
    });
    index.highest_file_uid = 4;
    index
}
fn expected_meta(uid: u64) -> NodeMeta {
    NodeMeta {
        file_uid: uid,
        ..meta(900)
    }
}

#[test]
fn reclaim_node_creation_preserves_full_metadata_without_touching_existing_nodes() {
    let mut index = index();
    let before = index.clone();
    let original = directory();
    let expected = original.reclaimed_metadata_node("/archive", 5).unwrap();
    index
        .reference_reclaimed_node("/archive", 5, &original)
        .unwrap();
    assert_eq!(
        index.find_directory("/archive").unwrap().meta,
        expected_meta(5)
    );
    assert_eq!(index.find_directory("/archive").unwrap().xattrs, xattrs());
    assert_eq!(
        index.root.meta, before.root.meta,
        "原父节点的时间不能被随手重写"
    );
    assert_eq!(index.root.files, before.root.files);
    assert_eq!(
        index.root.subdirs[..before.root.subdirs.len()],
        before.root.subdirs
    );
    assert_eq!(index.highest_file_uid, 5);
    let IndexEntry::Directory { node, .. } = expected else {
        panic!("directory")
    };
    assert_eq!(index.find_directory("archive"), Some(&node));
    let link = link();
    index
        .reference_reclaimed_node("archive/link", 6, &link)
        .unwrap();
    let target = index.find_file("archive/link").unwrap();
    assert_eq!(target.meta, expected_meta(6));
    assert_eq!(target.xattrs, xattrs());
    assert_eq!(target.symlink.as_deref(), Some("../missing"));
    assert_eq!(target.open_for_write, Some(false));
    assert!(target.extents.is_empty());
}

#[test]
fn reclaim_node_creation_rejects_stale_uids_collisions_and_invalid_sources_atomically() {
    let mut invalid = vec![directory(), link()];
    if let IndexEntry::Directory { node, .. } = &mut invalid[0] {
        node.files.push(FileNode::default());
    }
    if let IndexEntry::File { node, .. } = &mut invalid[1] {
        node.extents.push(Extent {
            partition: 'b',
            start_block: 3,
            byte_count: 1,
            byte_offset: 0,
            file_offset: 0,
        });
    }
    for (path, uid, source) in [
        ("/archive", 4, directory()),
        ("/archive", 6, directory()),
        ("/kept", 5, directory()),
        ("/link", 5, directory()),
        ("/missing/child", 5, directory()),
        ("/", 5, directory()),
        ("/archive//child", 5, directory()),
    ]
    .into_iter()
    .chain(invalid.into_iter().map(|source| ("/archive", 5, source)))
    {
        let mut index = index();
        let before = index.to_xml().unwrap();
        assert!(
            index.reference_reclaimed_node(path, uid, &source).is_err(),
            "{path}/{uid}"
        );
        assert_eq!(index.to_xml().unwrap(), before);
    }
}

#[test]
fn root_and_directory_preservation_keeps_children_uids_and_all_original_attributes() {
    let mut index = index();
    let children = index.root.subdirs.clone();
    let files = index.root.files.clone();
    let uid = index.root.meta.file_uid;
    index
        .preserve_reclaimed_metadata("/", &directory())
        .unwrap();
    assert_eq!(index.root.meta, expected_meta(uid));
    assert_eq!(index.root.xattrs, xattrs());
    assert_eq!(index.root.subdirs, children);
    assert_eq!(index.root.files, files);
    let parent = index.root.meta.clone();
    let dir = index.root.subdirs[0].clone();
    index
        .preserve_reclaimed_metadata("/kept", &directory())
        .unwrap();
    assert_eq!(index.root.subdirs[0].meta, expected_meta(dir.meta.file_uid));
    assert_eq!(index.root.subdirs[0].xattrs, xattrs());
    assert_eq!(index.root.subdirs[0].files, dir.files);
    assert_eq!(index.root.meta, parent, "属性迁移不改父目录时间");
    assert_eq!(index.highest_file_uid, 4);
}

#[test]
fn link_preservation_keeps_target_text_and_uid_without_dereferencing() {
    let mut index = index();
    let parent = index.root.clone();
    index.preserve_reclaimed_metadata("/link", &link()).unwrap();
    let node = &index.root.files[0];
    assert_eq!(node.meta, expected_meta(4));
    assert_eq!(node.xattrs, xattrs());
    assert_eq!(node.symlink.as_deref(), Some("../missing"));
    assert_eq!(node.open_for_write, Some(false));
    assert!(node.extents.is_empty());
    assert_eq!(node.length, 0);
    assert_eq!(index.root.meta, parent.meta);
    assert_eq!(index.root.subdirs, parent.subdirs);
}

#[test]
fn invalid_sources_targets_and_wrong_types_leave_the_entire_index_untouched() {
    let IndexEntry::Directory { node: dir, .. } = directory() else {
        unreachable!()
    };
    let IndexEntry::File { node: sym, .. } = link() else {
        unreachable!()
    };
    let bad_dirs = [
        DirectoryNode {
            delta_fields: Some(Default::default()),
            ..dir.clone()
        },
        DirectoryNode {
            files: vec![FileNode::default()],
            ..dir.clone()
        },
        DirectoryNode {
            subdirs: vec![DirectoryNode::default()],
            ..dir.clone()
        },
        DirectoryNode {
            meta: NodeMeta {
                file_uid: 0,
                ..dir.meta.clone()
            },
            ..dir.clone()
        },
        DirectoryNode {
            xattrs: vec![xattrs()[0].clone(), xattrs()[0].clone()],
            ..dir.clone()
        },
    ];
    let bad_links = [
        FileNode {
            symlink: None,
            ..sym.clone()
        },
        FileNode {
            open_for_write: Some(true),
            ..sym.clone()
        },
        FileNode {
            delta_fields: Some(Default::default()),
            ..sym.clone()
        },
        FileNode {
            extents: vec![Extent {
                partition: 'b',
                start_block: 3,
                byte_count: 1,
                byte_offset: 0,
                file_offset: 0,
            }],
            ..sym.clone()
        },
        FileNode {
            symlink: Some("different".into()),
            ..sym.clone()
        },
        FileNode {
            length: 1,
            ..sym.clone()
        },
    ];
    for source in bad_dirs
        .into_iter()
        .map(|node| IndexEntry::Directory {
            path: "source".into(),
            node,
        })
        .chain(bad_links.into_iter().map(|node| IndexEntry::File {
            path: "source".into(),
            node,
        }))
    {
        let mut index = index();
        let before = index.root.clone();
        let highest = index.highest_file_uid;
        let path = if matches!(source, IndexEntry::Directory { .. }) {
            "/kept"
        } else {
            "/link"
        };
        assert!(index.preserve_reclaimed_metadata(path, &source).is_err());
        assert_eq!(index.root, before);
        assert_eq!(index.highest_file_uid, highest);
    }
    for (path, source) in [
        ("/link", directory()),
        ("/kept", link()),
        ("/kept/body", link()),
        ("/missing", directory()),
        ("/missing/link", link()),
        ("/", link()),
        ("/../kept", directory()),
    ] {
        let mut index = index();
        let before = index.root.clone();
        assert!(index.preserve_reclaimed_metadata(path, &source).is_err());
        assert_eq!(index.root, before);
    }
}
