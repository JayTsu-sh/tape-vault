#![cfg(feature = "fdb")]

use tape_rs::managed_catalog::{
    ActiveFileRequest, ManagedCatalog, PublishOutcome, ResolvedPath, UploadReceiptOutcome,
};

/// Called by the isolated simulator's v9 original publication fixture. Cargo
/// integration tests link the ordinary library (without cfg(test)).
#[tokio::test]
#[ignore = "隔离 FDB 与分页正文原组种子；由内部模拟器夹具调用"]
async fn normal_v9_isolated_reader() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let request: ActiveFileRequest =
        serde_json::from_str(&std::env::var("V9_READER_REQUEST").unwrap()).unwrap();
    let path: Vec<u8> = serde_json::from_str(&std::env::var("V9_READER_PATH").unwrap()).unwrap();
    let root: Vec<u8> = serde_json::from_str(&std::env::var("V9_READER_ROOT").unwrap()).unwrap();
    let count: usize = std::env::var("V9_READER_COUNT").unwrap().parse().unwrap();
    let phase = std::env::var("V9_READER_PHASE").unwrap();
    let first_block: u64 = std::env::var("V9_READER_FIRST_BLOCK")
        .unwrap()
        .parse()
        .unwrap();
    let copy_id = uuid::Uuid::parse_str(&std::env::var("V9_READER_COPY").unwrap()).unwrap();
    let volume = uuid::Uuid::parse_str(&std::env::var("V9_READER_VOLUME").unwrap()).unwrap();
    let expected_attributes: Vec<u8> =
        serde_json::from_str(&std::env::var("V9_READER_ATTRIBUTES").unwrap()).unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let serial = &request.library_serial;
    let route = catalog.active_library_route(serial).await.unwrap().unwrap();
    let metadata = catalog
        .resolve_active_metadata_for_route(serial, &path, route)
        .await;
    let listed = catalog
        .list_active_children_for_route(serial, &root, None, 100, route)
        .await;
    let read = catalog
        .resolve_active_read(
            serial,
            &path,
            std::path::Path::new("v9-must-use-fdb-layout"),
        )
        .await;
    let result = catalog.active_upload_result(&request, route).await;
    let receipt = catalog
        .active_upload_receipt(&request, route, 1 << 20)
        .await;
    let node = catalog.node(request.namespace, request.file_id).await;
    let head = catalog.file_head(request.namespace, request.file_id).await;
    let copy = catalog
        .physical_copy(request.namespace, request.file_id, copy_id)
        .await;
    let reverse = catalog.copies_on_volume(volume, None, 100).await;
    let mut attributes = Vec::new();
    let attributes_result = catalog
        .node_attributes_to(request.namespace, request.file_id, &mut attributes)
        .await;
    match phase.as_str() {
        "published" | "settled" => {
            assert!(
                matches!(metadata.unwrap(), Some(ResolvedPath::File { id, head, copy, .. }) if id == request.file_id && head.version == 1 && head.size == request.expected_size && copy.content_digest == request.expected_digest)
            );
            assert_eq!(listed.unwrap().unwrap().items.len(), count);
            let reverse = reverse.unwrap();
            assert_eq!(reverse.items.len(), count);
            assert!(
                reverse
                    .items
                    .iter()
                    .any(|copy| copy.file_id == request.file_id
                        && copy.copy_id == copy_id
                        && copy.version == 1)
            );
            let node = node.unwrap().unwrap();
            assert_eq!(node.kind, tape_rs::managed_catalog::NodeKind::File);
            assert_eq!(node.parent, request.parent);
            assert_eq!(node.name, request.name);
            assert!(node.attributes.is_some());
            let head = head.unwrap().unwrap();
            assert_eq!(head.copy_id, copy_id);
            assert_eq!(head.size, request.expected_size);
            assert_eq!(head.version, 1);
            let copy = copy.unwrap().unwrap();
            assert_eq!(copy.content_digest, request.expected_digest);
            assert_eq!(copy.size, request.expected_size);
            assert!(attributes_result.unwrap());
            assert_eq!(attributes, expected_attributes);
            let read = read.unwrap().unwrap();
            assert_eq!(read.id, request.file_id);
            assert_eq!(read.physical.length, request.expected_size);
            assert_eq!(read.physical.extents.len(), 1);
            assert_eq!(read.physical.extents[0].start_block, first_block);
            assert_eq!(read.physical.extents[0].byte_count, request.expected_size);
            assert_eq!(result.unwrap(), Some(PublishOutcome::AlreadyApplied(1)));
            assert!(
                matches!(receipt.unwrap(), UploadReceiptOutcome::Committed(value) if value.receipt.file_id == request.file_id && value.version == 1 && value.receipt.content_digest == request.expected_digest)
            );
        }
        "staged" => {
            assert!(metadata.unwrap().is_none());
            assert!(listed.unwrap().unwrap().items.is_empty());
            assert!(reverse.unwrap().items.is_empty());
            assert!(node.unwrap().is_none());
            assert!(head.unwrap().is_none());
            assert!(copy.unwrap().is_none());
            assert!(!attributes_result.unwrap());
            assert!(attributes.is_empty());
            assert!(read.unwrap().is_none());
            assert_eq!(result.unwrap(), None);
            assert!(matches!(
                receipt.unwrap(),
                UploadReceiptOutcome::Unconfirmed
            ));
        }
        "corrupt" => {
            assert!(metadata.is_err());
            assert!(listed.is_err());
            assert!(reverse.is_err());
            assert!(node.is_err());
            assert!(head.is_err());
            assert!(copy.is_err());
            assert!(attributes_result.is_err());
            assert!(attributes.is_empty());
            assert!(read.is_err());
            assert!(result.is_err());
            assert!(receipt.is_err());
        }
        "corrupt_history" => {
            assert!(copy.is_err());
            assert!(read.is_err());
            assert!(result.is_err());
            assert!(receipt.is_err());
        }
        other => panic!("unknown isolated reader fixture phase {other}"),
    }
}
