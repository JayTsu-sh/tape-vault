use super::*;

use crate::managed_catalog::reservation::ActiveUploadProgress;

pub(super) struct Group<'a> {
    pub route: ActiveLibraryRoute,
    pub intents: &'a [ActiveFileIntent],
    pub paths: &'a [Vec<u8>],
    pub root: &'a [u8],
    pub spool: &'a std::path::Path,
}

impl Group<'_> {
    pub(super) async fn assert_visibility(&self, catalog: &ManagedCatalog, published: bool) {
        let Self {
            route,
            intents,
            paths,
            root,
            spool,
        } = *self;
        assert_eq!(intents.len(), 17);
        assert_eq!(paths.len(), intents.len());
        let serial = &intents[0].library_serial;
        let listed = catalog
            .list_active_children_for_route(serial, root, None, 100, route)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            listed.items.len(),
            if published { intents.len() } else { 0 }
        );
        assert_s3_visibility(catalog, route, intents, spool, published).await;
        for (intent, path) in intents.iter().zip(paths) {
            let request = intent.request();
            let metadata = catalog
                .resolve_active_metadata_for_route(serial, path, route)
                .await
                .unwrap();
            let result = catalog.active_upload_result(&request, route).await.unwrap();
            let progress = catalog
                .active_upload_progress(&request, route)
                .await
                .unwrap();
            let receipt = catalog
                .active_upload_receipt(&request, route, 1 << 20)
                .await
                .unwrap();
            if !published {
                assert!(metadata.is_none());
                assert!(result.is_none());
                assert!(matches!(progress, ActiveUploadProgress::Pending));
                assert!(matches!(receipt, UploadReceiptOutcome::Unconfirmed));
                continue;
            }
            assert!(
                listed
                    .items
                    .iter()
                    .any(|item| item.name == intent.name && item.id == intent.file_id)
            );
            assert!(
                matches!(metadata, Some(ResolvedPath::File { id, head, copy, .. })
            if id == intent.file_id && head.version == 1 && head.size == intent.expected_size
                && copy.content_digest == intent.expected_digest)
            );
            assert_eq!(result, Some(PublishOutcome::AlreadyApplied(1)));
            assert!(matches!(
                progress,
                ActiveUploadProgress::Terminal(PublishOutcome::AlreadyApplied(1))
            ));
            assert!(matches!(receipt, UploadReceiptOutcome::Committed(original)
            if original.receipt.file_id == intent.file_id && original.version == 1));
        }
    }
}

// These lookups must work without dispatching a drive command. Published
// GETs run separately on the new owner's fenced worker.
async fn assert_s3_visibility(
    catalog: &ManagedCatalog,
    route: ActiveLibraryRoute,
    intents: &[ActiveFileIntent],
    spool: &std::path::Path,
    published: bool,
) {
    use crate::daemon::{file_service::FileService, http::s3, runtime::RuntimeContext};
    use axum::body::Body;
    use hyper::service::Service;
    use hyper_util::service::TowerToHyperService;
    use std::sync::{Arc, Mutex, mpsc};

    let serial = &intents[0].library_serial;
    let bucket = s3::bucket_name(serial, &intents[0].pool_id.unwrap().to_string());
    let gateway = Arc::new(RuntimeContext {
        status: Default::default(),
        files: FileService::new(spool.join("metadata")).unwrap(),
        exec: Mutex::new(mpsc::channel().0),
        node: Mutex::new(mpsc::channel().0),
        client_addrs: Default::default(),
        wait_timeout: std::time::Duration::from_secs(1),
    });
    let router = TowerToHyperService::new(s3::loaded_drive_router(
        Arc::new(catalog.clone()),
        [(serial.clone(), route)].into(),
        gateway,
        Default::default(),
        vec![],
    ));
    let request = |method: &str, uri: String| {
        router.call(
            axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
    };
    let response = request("GET", format!("/{bucket}?list-type=2"))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let xml = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let xml = std::str::from_utf8(&xml).unwrap();
    assert_eq!(
        xml.matches("<Key>").count(),
        if published { intents.len() } else { 0 }
    );
    assert!(xml.contains("<IsTruncated>false</IsTruncated>"));
    for intent in intents {
        let key = std::str::from_utf8(&intent.name).unwrap();
        let url = format!("/{bucket}/{key}");
        let head = request("HEAD", url.clone()).await.unwrap();
        if published {
            assert!(xml.contains(&format!("<Key>{key}</Key>")));
            assert_eq!(head.status(), 200, "{key}");
            assert_eq!(
                head.headers()["content-length"],
                intent.expected_size.to_string()
            );
        } else {
            assert_eq!(head.status(), 404, "{key}");
            assert_eq!(request("GET", url).await.unwrap().status(), 404, "{key}");
        }
    }
}
