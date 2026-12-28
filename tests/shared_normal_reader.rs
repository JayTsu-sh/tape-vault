#![cfg(feature = "fdb")]

use tape_rs::{
    ltfs::index::Extent,
    managed_catalog::{ActiveFileRequest, ManagedCatalog, PublishOutcome, UploadReceiptOutcome},
};

/// Launched from the isolated shared-record simulator fixture. This binary
/// links the ordinary library rather than the unit-test configuration.
#[test]
#[ignore = "隔离 FDB 与共享正文原组种子；由模拟器夹具调用"]
fn normal_shared_isolated_reader() {
    std::thread::Builder::new().stack_size(32 * 1024 * 1024).spawn(|| {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
            let members: Vec<(ActiveFileRequest, Vec<u8>, Vec<Extent>)> = serde_json::from_str(&std::env::var("SHARED_NORMAL_MEMBERS").unwrap()).unwrap();
            let phase = std::env::var("SHARED_NORMAL_PHASE").unwrap();
            let _network = unsafe { foundationdb::boot() };
            let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
            for (request, path, expected) in members {
                let serial = &request.library_serial;
                let route = catalog.active_library_route(serial).await.unwrap().unwrap();
                let read = catalog.resolve_active_read(serial, &path, std::path::Path::new("shared-must-use-fdb-layout")).await;
                let result = catalog.active_upload_result(&request, route).await;
                let receipt = catalog.active_upload_receipt(&request, route, 1 << 20).await;
                if phase == "damaged" {
                    assert!(read.is_err());
                    assert!(result.is_err());
                    assert!(receipt.is_err());
                } else {
                    let read = read.unwrap().unwrap();
                    assert_eq!(read.id, request.file_id);
                    assert_eq!(read.physical.length, request.expected_size);
                    assert_eq!(read.physical.extents, expected);
                    assert_eq!(result.unwrap(), Some(PublishOutcome::AlreadyApplied(1)));
                    assert!(matches!(receipt.unwrap(), UploadReceiptOutcome::Committed(value) if value.receipt.file_id == request.file_id && value.version == 1 && value.receipt.content_digest == request.expected_digest));
                }
            }
        });
    }).unwrap().join().unwrap();
}
