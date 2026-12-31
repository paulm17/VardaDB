use serde_json::{json, Value};
use std::sync::Arc;
use vardadb::bridge::sqlite_resolver::SqliteResolver;
use vardadb::engine::schema::Schema;
use vardadb::server::bulk_ingest::BulkRecord;
use vardadb::storage::backend::Storage;
use vardadb::storage::sqlite_backend::DEFAULT_VECTOR_DIMS;

const SDL: &str = r#"
type Doc {
    title: String @search(by: [term])
    body: String @search(by: [fulltext, trigram])
    status: String
    code: String @unique
    embedding: [Float] @vector
}
"#;

struct Db {
    _dir: tempfile::TempDir,
    storage: Arc<Storage>,
    resolver: SqliteResolver,
    schema: Schema,
}

fn open() -> Db {
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(Storage::new(dir.path(), None).unwrap());
    Db {
        resolver: SqliteResolver::new(storage.clone(), "default"),
        schema: Schema::load_from_sdl(SDL).unwrap(),
        storage,
        _dir: dir,
    }
}

fn unit_vector(index: usize) -> Vec<f64> {
    let mut v = vec![0.0; DEFAULT_VECTOR_DIMS];
    v[index] = 1.0;
    v
}

fn doc(uid: u64, title: &str, body: &str, status: &str, embedding: Vec<f64>) -> BulkRecord {
    let fields = json!({"title": title, "body": body, "status": status, "embedding": embedding});
    BulkRecord {
        type_name: "Doc".to_string(),
        uid: Some(uid),
        fields: serde_json::from_value(fields).unwrap(),
    }
}

impl Db {
    fn load(&self, records: &[BulkRecord]) {
        self.resolver
            .batch_create_nodes(records, &self.schema.type_metadata)
            .unwrap();
    }

    async fn run(&self, query: &str) -> Value {
        let response = self
            .schema
            .execute_with_resolver(query, Box::new(self.resolver.clone()))
            .await;
        serde_json::from_str(&response).unwrap()
    }

    async fn find(&self, filter: &str) -> Vec<String> {
        let json = self
            .run(&format!("{{ queryDoc(filter: {{ {filter} }}) {{ uid }} }}"))
            .await;
        assert!(json.get("errors").is_none(), "{json}");
        let mut uids: Vec<String> = json["data"]["queryDoc"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["uid"].as_str().unwrap().to_string())
            .collect();
        uids.sort();
        uids
    }

    fn nearest(&self, index: usize) -> (u64, f64) {
        self.storage
            .search_vectors("default", &unit_vector(index), 1)
            .unwrap()[0]
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn bulk_loaded_records_are_searchable() {
    let db = open();
    db.load(&[
        doc(1001, "alpha", "running quickly", "draft", unit_vector(0)),
        doc(1002, "beta", "runs slowly", "published", unit_vector(1)),
    ]);

    assert_eq!(db.find(r#"title: { allofterms: "alpha" }"#).await, ["1001"]);
    // Stemmed text, alone and combined with a structured filter.
    assert_eq!(db.find(r#"body: { alloftext: "run" }"#).await, ["1001", "1002"]);
    assert_eq!(
        db.find(r#"body: { alloftext: "run" }, status: { eq: "published" }"#).await,
        ["1002"]
    );
    assert_eq!(db.nearest(0), (1001, 0.0));
    assert_eq!(db.nearest(1), (1002, 0.0));
}

#[tokio::test(flavor = "multi_thread")]
async fn bulk_reimport_replaces_search_rows() {
    let db = open();
    db.load(&[
        doc(1001, "alpha", "original words", "draft", unit_vector(0)),
        doc(1002, "beta", "untouched", "draft", unit_vector(1)),
    ]);
    // Replaced by a later batch, and twice within the same batch.
    db.load(&[
        doc(1001, "gamma", "interim words", "draft", unit_vector(2)),
        doc(1001, "delta", "final words", "draft", unit_vector(3)),
    ]);

    for stale in ["alpha", "gamma"] {
        let filter = format!(r#"title: {{ allofterms: "{stale}" }}"#);
        assert!(db.find(&filter).await.is_empty(), "{stale} still matches");
    }
    assert_eq!(db.find(r#"title: { allofterms: "delta" }"#).await, ["1001"]);
    assert_eq!(db.nearest(3), (1001, 0.0));

    // Stored data and sort order must agree with the search index.
    let sorted = db.run("{ queryDoc(sort: { title: ASC }) { uid title } }").await;
    assert_eq!(
        sorted["data"]["queryDoc"],
        json!([{"uid": "1002", "title": "beta"}, {"uid": "1001", "title": "delta"}])
    );

    let backend = db.storage.backends.get("default").unwrap().clone();
    let conn = backend.get_reader().unwrap();
    for table in [
        "fts_data",
        "fts_scope_data",
        "fts_term_data",
        "fts_scope_term_data",
        "fts_trigram_data",
        "fts_scope_trigram_data",
        "vec_data",
    ] {
        let n: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2, "{table}: one row per record");
    }
    backend.return_reader(conn);
}

#[tokio::test(flavor = "multi_thread")]
async fn bulk_load_keeps_records_with_unusable_vectors() {
    let db = open();
    db.load(&[
        doc(1001, "alpha", "text", "draft", vec![1.0, 2.0]),
        doc(1002, "beta", "text", "draft", unit_vector(1)),
    ]);
    assert_eq!(db.find(r#"title: { allofterms: "alpha" }"#).await, ["1001"]);
    assert_eq!(db.nearest(0).0, 1002, "only the valid vector is indexed");
}

fn coded(uid: u64, title: &str, code: Value) -> BulkRecord {
    let fields = json!({"title": title, "code": code});
    BulkRecord {
        type_name: "Doc".to_string(),
        uid: Some(uid),
        fields: serde_json::from_value(fields).unwrap(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn bulk_load_enforces_unique_fields() {
    let db = open();
    let load = |records: &[BulkRecord]| {
        db.resolver
            .batch_create_nodes(records, &db.schema.type_metadata)
            .unwrap()
    };

    // A duplicate within the batch is skipped and leaves nothing behind;
    // records around it still load, and nulls never collide.
    let skipped = load(&[
        coded(1, "first", json!("a")),
        coded(2, "duplicate", json!("a")),
        coded(3, "third", json!("b")),
        coded(4, "null", Value::Null),
        coded(5, "null", Value::Null),
    ]);
    assert_eq!(skipped, 1);
    assert_eq!(db.find(r#"code: { eq: "a" }"#).await, ["1"]);
    assert!(db.find(r#"title: { allofterms: "duplicate" }"#).await.is_empty());
    assert_eq!(db.find(r#"title: { allofterms: "null" }"#).await, ["4", "5"]);
    let all = db.run("{ queryDoc { uid } }").await;
    assert_eq!(all["data"]["queryDoc"].as_array().unwrap().len(), 4);

    // Duplicates are caught across batches and by normal creates.
    assert_eq!(load(&[coded(6, "late", json!("b"))]), 1);
    let created = db
        .run(r#"mutation { createDoc(input: { code: "b" }) { uid } }"#)
        .await;
    assert!(created.get("errors").is_some(), "{created}");

    // Re-importing a record is not a duplicate of itself, and changing its
    // value frees the old one.
    assert_eq!(load(&[coded(1, "first", json!("a"))]), 0);
    assert_eq!(load(&[coded(1, "first", json!("c"))]), 0);
    assert!(db.find(r#"code: { eq: "a" }"#).await.is_empty());
    assert_eq!(db.find(r#"code: { eq: "c" }"#).await, ["1"]);
    assert_eq!(load(&[coded(7, "reuse", json!("a"))]), 0);
    assert_eq!(db.find(r#"code: { eq: "a" }"#).await, ["7"]);
}
