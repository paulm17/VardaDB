//! Reproduces the two slow paths of the Archon app: startup, and loading a verse
//! on the new_gospel page. Works on copies of the app's databases, never the originals.
//!
//! Setup: put copies of the app's `db_data/` files in `target/archon-bench-data/db_data/`
//! (or point ARCHON_BENCH_DATA at a folder that contains `db_data/`).
//!
//! Usage: `cargo run [--release] --example archon_app_bench [-- startup|verse]`

use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use async_graphql::{Request, Variables};
use serde_json::{json, Value};
use vardadb::bridge::sqlite_resolver::SqliteResolver;
use vardadb::engine::schema::Schema;
use vardadb::storage::backend::Storage;

const RUNS: usize = 5;

const NEW_GOSPEL_VERSE: &str = "query($number: Int!) {
  queryNewGospelVerse(filter: { number: { eq: $number } }) {
    uid id number pericope text notes assembledVerseMarks supportingReferences { id display }
  } }";

const PERICOPES: &str = "{ queryNewGospelVerse { number pericope } }";

const INTERLINEAR: &str = r#"query($bookCode: String!, $chapter: Int!, $verse: Int!) {
  queryVerse(filter: {
    chunkType: { eq: "single_verse" } number: { eq: $verse }
    chapter: { number: { eq: $chapter } bookTranslation: {
      book: { code: { eq: $bookCode } } translation: { code: { eq: "interlinear" } } } }
  }) {
    interlinearTokens { tokenIndex strong reference transliteration original englishGloss grammar }
    alignments { wordIndex hebrewWord englishGloss lemma { strongsId lemmaText gloss } }
  } }"#;

const LINKED_VERSES: &str = r#"query($bookCode: String!, $chapter: Int!, $verse: Int!) {
  queryVerse(filter: {
    chunkType: { eq: "single_verse" } number: { eq: $verse }
    chapter: { number: { eq: $chapter } bookTranslation: { book: { code: { eq: $bookCode } } } }
  }) {
    id number metadata
    verseContents { id text type lemma strong morph gloss tokenIndex translation { id code name } }
    interlinearTokens { tokenIndex strong reference transliteration original englishGloss grammar }
    alignments { wordIndex hebrewWord englishGloss lemma { strongsId lemmaText gloss } }
  } }"#;

/// Same verse filter, returning only ids: separates finding verses from loading their fields.
const FILTER_ONLY: &str = r#"query($bookCode: String!, $chapter: Int!, $verse: Int!) {
  queryVerse(filter: {
    chunkType: { eq: "single_verse" } number: { eq: $verse }
    chapter: { number: { eq: $chapter } bookTranslation: { book: { code: { eq: $bookCode } } } }
  }) { id } }"#;

fn main() {
    let data = std::env::var("ARCHON_BENCH_DATA").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/target/archon-bench-data").to_string()
    });
    // The database registry holds paths relative to the app folder.
    std::env::set_current_dir(&data).expect("no benchmark data; see the setup note in this file");
    let only = std::env::args().nth(1);
    let build = if cfg!(debug_assertions) { "debug" } else { "release" };
    println!("== {build} build");

    let start = Instant::now();
    let storage = Arc::new(Storage::new("./db_data", None).expect("open storage"));
    println!("startup: open databases          {:9.1} ms", ms(start));

    if only.as_deref() != Some("verse") {
        let config = vardadb::config::LLMConfig {
            provider: "mlx".into(),
            port: 18099, // not the app's port, so a running app cannot answer
            ..Default::default()
        };
        let start = Instant::now();
        let outcome = vardadb::llm::MlxEngine::start(config);
        println!(
            "startup: start model server      {:9.1} ms  ({})",
            ms(start),
            outcome.map(|_| "started".to_string()).unwrap_or_else(|e| e.to_string())
        );
    }
    if only.as_deref() == Some("startup") {
        return;
    }

    let start = Instant::now();
    let gospel = schema(&storage, "new_gospel");
    let archon = schema(&storage, "archondb");
    println!("first request: load both schemas {:9.1} ms", ms(start));

    let rt = tokio::runtime::Runtime::new().unwrap();
    let luke = json!({ "bookCode": "Luke", "chapter": 1, "verse": 1 });
    rt.block_on(async {
        bench("new_gospel verse", || run(&gospel, NEW_GOSPEL_VERSE, json!({ "number": 1 }))).await;
        bench("new_gospel pericope list", || run(&gospel, PERICOPES, json!({}))).await;
        bench("verse filter, ids only", || run(&archon, FILTER_ONLY, luke.clone())).await;
        bench("interlinear verse", || run(&archon, INTERLINEAR, luke.clone())).await;
        bench("linked verses", || run(&archon, LINKED_VERSES, luke.clone())).await;
        // The page awaits these one after the other.
        bench("WHOLE VERSE LOAD", || async {
            run(&gospel, NEW_GOSPEL_VERSE, json!({ "number": 1 })).await
                + run(&archon, INTERLINEAR, luke.clone()).await
                + run(&archon, LINKED_VERSES, luke.clone()).await
        })
        .await;
    });
}

fn schema(storage: &Arc<Storage>, db: &str) -> Schema {
    let sdl = std::fs::read_to_string(format!("db_data/{db}_schema.graphql")).expect("schema");
    Schema::load_with_resolver(&sdl, SqliteResolver::new(storage.clone(), db)).expect("load schema")
}

/// Runs one query and returns how many top-level rows it gave.
async fn run(schema: &Schema, query: &str, vars: Value) -> usize {
    let response = schema.execute(Request::new(query).variables(Variables::from_json(vars))).await;
    assert!(response.errors.is_empty(), "{:?}", response.errors);
    let data = response.data.into_json().unwrap();
    let rows = data.as_object().unwrap().values().map(|v| v.as_array().map_or(0, Vec::len)).sum();
    assert!(rows > 0, "query returned nothing: {query}");
    rows
}

async fn bench<F: Future<Output = usize>>(name: &str, f: impl Fn() -> F) {
    let start = Instant::now();
    let rows = f().await;
    let first = ms(start);
    let mut times = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        let start = Instant::now();
        assert_eq!(f().await, rows, "{name}: row count changed between runs");
        times.push(ms(start));
    }
    times.sort_by(f64::total_cmp);
    println!("{name:<26} first {first:8.1} ms   median {:8.1} ms   {rows} rows", times[RUNS / 2]);
}

fn ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}
