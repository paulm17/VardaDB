//! Text, vector and hybrid search benchmarks over a generated corpus.
//!
//! `planner_bench` runs against ArchonDB, whose search indexes are empty, so
//! it cannot measure search. This suite builds its own deterministic corpus in
//! a temp directory and needs no external data:
//!
//!   cargo bench --bench search_bench -- --save-baseline main
//!   cargo bench --bench search_bench -- --baseline main
//!
//! Every scenario checks its result against known answers before it is timed,
//! so an empty index or a swallowed error cannot be recorded as a fast result.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_graphql::{indexmap::IndexMap, Name, Value};
use criterion::{criterion_group, criterion_main, Criterion};
use tempfile::TempDir;
use vardadb::bridge::sqlite_resolver::SqliteResolver;
use vardadb::engine::resolver::{QueryTypeMetadata, Resolver};
use vardadb::engine::schema::Schema;
use vardadb::server::bulk_ingest::BulkRecord;
use vardadb::storage::backend::Storage;
use vardadb::storage::sqlite_backend::set_configured_vector_dims;

const DB: &str = "default";
/// `Doc` is the queried type. `Note` holds the same number of rows with the
/// same text, so queries must scope by type in the shared FTS tables.
const DOCS: usize = 10_000;
const DIMS: usize = 1024;
const BODY_WORDS: usize = 40;

const SDL: &str = r#"
type Doc { body: String @search(by: [fulltext]) status: String }
type Note { body: String @search(by: [fulltext]) status: String }
"#;

// Planted terms with known match counts per type.
const COMMON: &str = "zorbak"; // every 2nd row: 5,000
const MID: &str = "quimbol"; // every 10th row: 1,000, all also COMMON
const RARE: &str = "vextrun"; // every 200th row (offset 7): 50

fn has_common(i: usize) -> bool {
    i % 2 == 0
}
fn has_mid(i: usize) -> bool {
    i % 10 == 0
}
fn has_rare(i: usize) -> bool {
    i % 200 == 7
}
/// 10% of rows, spread evenly across the planted terms.
fn is_published(i: usize) -> bool {
    (i / 10) % 10 == 0
}

/// SplitMix64: deterministic, so every run indexes the same corpus.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn body(rng: &mut Rng, i: usize) -> String {
    let mut words: Vec<String> = (0..BODY_WORDS)
        // Squaring skews towards low ids, giving frequent and infrequent words.
        .map(|_| format!("word{}", (rng.unit().powi(2) * 5_000.0) as usize))
        .collect();
    for (planted, term) in [
        (has_common(i), COMMON),
        (has_mid(i), MID),
        (has_rare(i), RARE),
    ] {
        if planted {
            // Varying term frequency gives BM25 something to rank.
            for _ in 0..1 + rng.next() % 3 {
                let at = rng.next() as usize % words.len();
                words.insert(at, term.to_string());
            }
        }
    }
    words.join(" ")
}

fn vector(rng: &mut Rng) -> Vec<f64> {
    (0..DIMS).map(|_| rng.unit() * 2.0 - 1.0).collect()
}

struct Fixture {
    rt: tokio::runtime::Runtime,
    schema: Schema,
    resolver: SqliteResolver,
    metadata: HashMap<String, QueryTypeMetadata>,
    /// Doc uid -> corpus position, for checking results.
    index_of: HashMap<u64, usize>,
    uids: Vec<u64>,
    vectors: Vec<Vec<f64>>,
    // Dropped last: the storage above still has files open in it.
    _dir: TempDir,
}

fn build_fixture() -> Fixture {
    let started = Instant::now();
    // Pin the size so environment overrides cannot change the workload.
    set_configured_vector_dims(DIMS);
    let dir = TempDir::new().expect("temp dir");
    let storage = Arc::new(Storage::new(dir.path(), Some(1)).expect("open storage"));
    let resolver = SqliteResolver::new(storage.clone(), DB);

    let mut rng = Rng(42);
    let mut uids = Vec::with_capacity(DOCS);
    let mut vectors = Vec::with_capacity(DOCS);
    let mut texts = Vec::with_capacity(DOCS * 2);
    for i in 0..DOCS {
        let text = body(&mut rng, i);
        let status = if is_published(i) { "published" } else { "draft" };
        for type_name in ["Doc", "Note"] {
            let fields = HashMap::from([
                ("body".to_string(), Value::String(text.clone())),
                ("status".to_string(), Value::String(status.to_string())),
            ]);
            let uid = resolver
                .create_node(type_name, fields, &[], &[], &HashMap::new(), None)
                .expect("create node");
            texts.push((uid, text.clone()));
            if type_name == "Doc" {
                let v = vector(&mut rng);
                storage.put_vector(DB, uid, v.clone()).expect("queue vector");
                uids.push(uid);
                vectors.push(v);
            }
        }
    }

    // Write the same index rows as `SqliteResolver::write_term_index`, but in
    // one transaction to keep setup short. The normal indexing path is
    // measured by `write/create_indexed_at_20k` instead.
    let backend = storage.backends.get(DB).expect("backend").clone();
    backend.wait_for_fts_scope_index().expect("scope index ready");
    backend
        .write_batch(|conn| {
            let mut main = conn.prepare(
                "INSERT INTO fts_data(uid, field, text_content) VALUES (?1, 'body.fulltext', ?2)",
            )?;
            let mut scope = conn.prepare(
                "INSERT INTO fts_scope_data(rowid, uid, field, text_content) VALUES (?1, ?2, 'body.fulltext', ?3)",
            )?;
            for (uid, text) in &texts {
                let rowid = main.insert((*uid as i64, text))?;
                scope.execute((rowid, format!("u{uid}"), text))?;
            }
            Ok(())
        })
        .expect("index text");

    // Vectors are written by a background worker; wait until all are indexed.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let conn = backend.get_reader().expect("reader");
        let n: i64 = conn
            .query_row("SELECT count(*) FROM vec_data", [], |r| r.get(0))
            .expect("count vectors");
        backend.return_reader(conn);
        if n as usize == DOCS {
            break;
        }
        assert!(Instant::now() < deadline, "only {n}/{DOCS} vectors indexed");
        std::thread::sleep(Duration::from_millis(20));
    }
    eprintln!("search_bench: corpus ready in {:.1?}", started.elapsed());

    let metadata = ["Doc", "Note"]
        .into_iter()
        .map(|t| {
            let meta = QueryTypeMetadata {
                uniques: vec![],
                inverses: vec![],
                relations: HashMap::new(),
            };
            (t.to_string(), meta)
        })
        .collect();

    Fixture {
        rt: tokio::runtime::Runtime::new().expect("tokio runtime"),
        schema: Schema::load_from_sdl(SDL).expect("load sdl"),
        resolver,
        metadata,
        index_of: uids.iter().enumerate().map(|(i, u)| (*u, i)).collect(),
        uids,
        vectors,
        _dir: dir,
    }
}

type Filter = HashMap<String, Value>;

fn filter(conditions: &[(&str, &str, &str)]) -> Filter {
    conditions
        .iter()
        .map(|(field, op, value)| {
            let mut inner = IndexMap::new();
            inner.insert(Name::new(op), Value::String(value.to_string()));
            (field.to_string(), Value::Object(inner))
        })
        .collect()
}

impl Fixture {
    fn scan(&self, filter: &Filter, first: Option<usize>) -> Vec<u64> {
        self.resolver.scan_nodes(
            "Doc",
            filter.clone(),
            HashMap::new(),
            first,
            None,
            None,
            &[],
            None,
            &self.metadata,
        )
    }

    fn count(&self, filter: &Filter) -> usize {
        self.resolver
            .count_nodes("Doc", filter.clone(), &[], None, &self.metadata)
    }

    fn graphql(&self, query: &str) -> String {
        self.rt.block_on(
            self.schema
                .execute_with_resolver(query, Box::new(self.resolver.clone())),
        )
    }

    /// First 10 rows must be distinct Docs that satisfy `matches`, and the
    /// count must equal the number of matching rows in the corpus.
    fn check_text(&self, name: &str, filter: &Filter, matches: impl Fn(usize) -> bool) {
        let rows = self.scan(filter, Some(10));
        assert_eq!(rows.len(), 10, "{name}: expected a full page");
        assert_eq!(rows.iter().collect::<HashSet<_>>().len(), 10, "{name}: duplicates");
        for uid in &rows {
            let i = *self
                .index_of
                .get(uid)
                .unwrap_or_else(|| panic!("{name}: {uid} is not a Doc"));
            assert!(matches(i), "{name}: row {i} does not match");
        }
        let expected = (0..DOCS).filter(|i| matches(*i)).count();
        assert_eq!(self.count(filter), expected, "{name}: wrong count");
    }

    /// Exact nearest neighbours, computed independently of the database.
    fn nearest(&self, query: &[f64], k: usize) -> HashSet<u64> {
        let mut all: Vec<(f64, u64)> = self
            .vectors
            .iter()
            .zip(&self.uids)
            .map(|(v, uid)| {
                let d = v.iter().zip(query).map(|(a, b)| (a - b).powi(2)).sum();
                (d, *uid)
            })
            .collect();
        all.sort_by(|a, b| a.0.total_cmp(&b.0));
        all.into_iter().take(k).map(|(_, uid)| uid).collect()
    }
}

fn data_len(response: &str, field: &str) -> usize {
    let json: serde_json::Value = serde_json::from_str(response).expect("parse response");
    assert!(json.get("errors").is_none(), "GraphQL errors: {json}");
    json["data"][field].as_array().expect("result list").len()
}

fn search_benchmark(c: &mut Criterion) {
    let fx = build_fixture();

    // Text ----------------------------------------------------------------
    let common = filter(&[("body", "alloftext", COMMON)]);
    let rare = filter(&[("body", "alloftext", RARE)]);
    let all_terms = filter(&[("body", "alloftext", &format!("{COMMON} {MID}"))]);
    let any_term = filter(&[("body", "anyoftext", &format!("{RARE} {MID}"))]);
    let narrow = filter(&[("body", "alloftext", COMMON), ("status", "eq", "published")]);
    let broad = filter(&[("body", "alloftext", COMMON), ("status", "eq", "draft")]);

    fx.check_text("common", &common, has_common);
    fx.check_text("rare", &rare, has_rare);
    fx.check_text("all_terms", &all_terms, |i| has_common(i) && has_mid(i));
    fx.check_text("any_term", &any_term, |i| has_rare(i) || has_mid(i));
    fx.check_text("narrow", &narrow, |i| has_common(i) && is_published(i));
    fx.check_text("broad", &broad, |i| has_common(i) && !is_published(i));

    let mut g = c.benchmark_group("text");
    for (name, f) in [
        ("common_first10", &common),
        ("rare_first10", &rare),
        ("all_terms_first10", &all_terms),
        ("any_term_first10", &any_term),
        ("filter_10pct_first10", &narrow),
    ] {
        g.bench_function(name, |b| b.iter(|| fx.scan(f, Some(10))));
    }
    g.bench_function("common_count", |b| b.iter(|| fx.count(&common)));
    // Around 200 ms per query, so the default 100 samples would take 20s+.
    g.sample_size(15);
    g.bench_function("filter_90pct_first10", |b| {
        b.iter(|| fx.scan(&broad, Some(10)))
    });
    g.finish();

    // Vector --------------------------------------------------------------
    let query = vector(&mut Rng(7));
    for k in [10, 100] {
        let got: HashSet<u64> = fx
            .resolver
            .search_vectors(&query, k)
            .into_iter()
            .map(|(uid, _)| uid)
            .collect();
        assert_eq!(got, fx.nearest(&query, k), "wrong {k} nearest neighbours");
    }

    let mut g = c.benchmark_group("vector");
    for k in [10, 100] {
        g.bench_function(format!("knn_{k}"), |b| {
            b.iter(|| fx.resolver.search_vectors(&query, k))
        });
    }
    g.finish();

    // Hybrid: search near a row that also contains the rare term, so it is
    // in both candidate lists and must rank in the first page. -------------
    let target = (0..DOCS).find(|i| has_rare(*i)).expect("rare row");
    let near = &fx.vectors[target];
    let hybrid = || fx.resolver.search_hybrid(RARE, "body", near, 10, true);
    let rows = hybrid();
    assert_eq!(rows.len(), 10, "hybrid: expected a full page");
    assert!(
        rows.iter().any(|(uid, _)| *uid == fx.uids[target]),
        "hybrid: row matching both text and vector is missing"
    );

    let mut g = c.benchmark_group("hybrid");
    g.bench_function("rare_k10", |b| b.iter(hybrid));
    g.finish();

    // GraphQL end to end ----------------------------------------------------
    let text_query = format!(
        r#"{{ queryDoc(filter: {{ body: {{ alloftext: "{COMMON}" }}, status: {{ eq: "published" }} }}, first: 10) {{ uid status _score }} }}"#
    );
    let hybrid_query = format!(
        r#"{{ hybridSearch(text: "{RARE}", field: "body", vector: {near:?}, k: 10) {{ uid distance }} }}"#
    );
    assert_eq!(data_len(&fx.graphql(&text_query), "queryDoc"), 10);
    assert_eq!(data_len(&fx.graphql(&hybrid_query), "hybridSearch"), 10);

    let mut g = c.benchmark_group("search_graphql");
    g.bench_function("text_filter_10pct", |b| b.iter(|| fx.graphql(&text_query)));
    g.bench_function("hybrid_k10", |b| b.iter(|| fx.graphql(&hybrid_query)));
    g.finish();

    // Writes run last because they grow the corpus. They go through the normal
    // create path, including text indexing. ---------------------------------
    let search_fields = HashMap::from([("body".to_string(), vec!["fulltext".to_string()])]);
    let marker = filter(&[("body", "alloftext", "insertcheck")]);
    let create = |text: &str| {
        let fields = HashMap::from([
            ("body".to_string(), Value::String(text.to_string())),
            ("status".to_string(), Value::String("draft".to_string())),
        ]);
        fx.resolver
            .create_node("Doc", fields, &[], &[], &search_fields, None)
            .expect("create node")
    };
    let uid = create("insertcheck");
    assert_eq!(fx.scan(&marker, Some(10)), vec![uid], "insert not searchable");

    let text = body(&mut Rng(9), 1);
    let mut g = c.benchmark_group("write");
    g.sample_size(20);
    g.bench_function("create_indexed_at_20k", |b| b.iter(|| create(&text)));

    let records: Vec<BulkRecord> = (0..1_000)
        .map(|_| BulkRecord {
            type_name: "Doc".to_string(),
            uid: None,
            fields: HashMap::from([
                ("body".to_string(), format!("bulkcheck {text}").into()),
                ("status".to_string(), "draft".into()),
            ]),
        })
        .collect();
    let bulk_load = || {
        fx.resolver
            .batch_create_nodes(&records, &fx.schema.type_metadata)
            .expect("bulk load")
    };
    bulk_load();
    let bulk_marker = filter(&[("body", "alloftext", "bulkcheck")]);
    assert_eq!(
        fx.count(&bulk_marker),
        records.len(),
        "bulk-loaded text is not searchable"
    );
    g.sample_size(10);
    g.bench_function("bulk_1000_indexed", |b| b.iter(bulk_load));
    g.finish();
}

criterion_group! {
    name = benches;
    // Short enough for the whole suite to finish in about a minute.
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(3));
    targets = search_benchmark
}
criterion_main!(benches);
