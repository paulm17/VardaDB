//! The R2/S3 backup worker uploads through OpenDAL. Its HTTP client is an
//! optional feature, so check that an upload really goes over the network.

use std::sync::{Arc, Mutex};

use axum::{body::Bytes, http::Uri, routing::put, Router};
use opendal::{services::S3, Operator};

#[tokio::test]
async fn uploads_reach_an_s3_compatible_server() {
    let received: Arc<Mutex<Vec<(String, Bytes)>>> = Arc::default();
    let log = received.clone();
    let app = Router::new().route(
        "/{*path}",
        put(move |uri: Uri, body: Bytes| async move {
            log.lock().unwrap().push((uri.path().to_string(), body));
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let operator = Operator::new(
        S3::default()
            .root("/")
            .bucket("backup")
            .endpoint(&endpoint)
            .region("auto")
            .access_key_id("test")
            .secret_access_key("test"),
    )
    .unwrap();
    operator.write("ab/abcdef", b"file contents".to_vec()).await.unwrap();

    let received = received.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].0, "/backup/ab/abcdef");
    assert_eq!(&received[0].1[..], b"file contents");
}
