//! Filters that combine a selective condition with one matching nearly every
//! row. The broad condition is checked on the remaining rows instead of being
//! listed in full; results must be the same either way.

use std::collections::HashMap;
use std::sync::Arc;

use vardadb::bridge::sqlite_resolver::SqliteResolver;
use vardadb::engine::resolver::{InverseInfo, QueryTypeMetadata};
use vardadb::query_planner::operators::{build_source_tree, ExecContext, FlowResult};
use vardadb::query_planner::{plan_candidates, runtime_for};
use vardadb::realtime::bus::MutationSource;
use vardadb::storage::backend::Storage;
use vardadb::storage::timestamp::Timestamp;

const POSTS: u64 = 1_500;
const USERS: u64 = 30;

/// Post `i` belongs to user `i % 30` and has rank `i % 50`. All are "post"
/// except every 100th, which is a "draft".
fn owner(i: u64) -> u64 {
    10_000 + i % USERS
}
fn kind(i: u64) -> &'static str {
    if i % 100 == 0 { "draft" } else { "post" }
}

struct Fixture {
    _dir: tempfile::TempDir,
    resolver: SqliteResolver,
    metadata: HashMap<String, QueryTypeMetadata>,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(Storage::new(dir.path(), None).unwrap());
    let resolver = SqliteResolver::new(storage, "default");
    let author = InverseInfo {
        field: "user".to_string(),
        inverse_type: "User".to_string(),
        inverse_field: "posts".to_string(),
        inverse_is_list: true,
    };
    let create = |ty: &str, uid: u64, data: serde_json::Value, inverses: &[InverseInfo]| {
        let data = data.as_object().unwrap().clone().into_iter().collect();
        resolver
            .create_node_internal(
                ty,
                uid,
                data,
                &[],
                inverses,
                &HashMap::new(),
                MutationSource::Local,
                Some(Timestamp::new(1_700_000_000_000 + uid, 0, 1)),
            )
            .unwrap();
    };
    for user in 0..USERS {
        create("User", owner(user), serde_json::json!({ "name": format!("u{user}") }), &[]);
    }
    for i in 1..=POSTS {
        create(
            "Post",
            i,
            serde_json::json!({ "kind": kind(i), "rank": i % 50, "user": owner(i).to_string() }),
            std::slice::from_ref(&author),
        );
    }
    let metadata = HashMap::from([
        (
            "Post".to_string(),
            QueryTypeMetadata {
                uniques: vec![],
                inverses: vec![author],
                relations: HashMap::from([("user".to_string(), "User".to_string())]),
            },
        ),
        (
            "User".to_string(),
            QueryTypeMetadata { uniques: vec![], inverses: vec![], relations: HashMap::new() },
        ),
    ]);
    Fixture { _dir: dir, resolver, metadata }
}

/// Runs only the candidate source, with no residual filter behind it.
/// Returns the uids and whether a predicate was checked per row.
fn candidates(fx: &Fixture, filter: serde_json::Value) -> (Vec<u64>, bool) {
    let filter: HashMap<String, async_graphql::Value> = filter
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), async_graphql::Value::from_json(v.clone()).unwrap()))
        .collect();
    let plan = plan_candidates("default", "Post", &filter, &[], &fx.metadata);
    let source = build_source_tree("Post", &plan.source).unwrap();
    let runtime = runtime_for(&fx.resolver, &fx.metadata);
    let mut ctx = ExecContext::new_with_explain(&runtime, "default", true);
    let FlowResult::Rows(batches) = source.execute(&mut ctx) else {
        panic!("source did not return rows");
    };
    let per_row = ctx
        .explain
        .stats()
        .iter()
        .any(|stat| stat.notes.iter().any(|note| note.contains("checked per row")));
    (batches.iter().flat_map(|b| b.0.iter().map(|e| e.uid)).collect(), per_row)
}

fn expected(keep: impl Fn(u64) -> bool) -> Vec<u64> {
    (1..=POSTS).filter(|i| keep(*i)).collect()
}

#[test]
fn broad_conditions_give_the_same_rows_as_listing_them() {
    let fx = fixture();
    let user = serde_json::json!({ "name": { "eq": "u7" } });

    // Relation + narrow + broad, the shape of the app's verse filter.
    let (rows, per_row) = candidates(
        &fx,
        serde_json::json!({ "user": user, "rank": { "eq": 7 }, "kind": { "eq": "post" } }),
    );
    assert!(per_row, "the broad condition should not be listed");
    assert_eq!(rows, expected(|i| i % USERS == 7 && i % 50 == 7 && kind(i) == "post"));
    assert!(!rows.is_empty());

    // The broad condition must still remove rows: some of user 10's are drafts.
    let user = serde_json::json!({ "name": { "eq": "u10" } });
    let (rows, per_row) =
        candidates(&fx, serde_json::json!({ "user": user, "kind": { "eq": "post" } }));
    assert!(per_row);
    assert_eq!(rows, expected(|i| i % USERS == 10 && kind(i) == "post"));
    assert!(rows.len() < (POSTS / USERS) as usize);

    // No relation: the narrow condition goes first whatever its name sorts as.
    let (rows, per_row) =
        candidates(&fx, serde_json::json!({ "rank": { "eq": 0 }, "kind": { "eq": "post" } }));
    assert!(per_row);
    assert_eq!(rows, expected(|i| i % 50 == 0 && kind(i) == "post"));
}

#[test]
fn conditions_that_match_little_or_nothing_still_work() {
    let fx = fixture();
    let (rows, per_row) =
        candidates(&fx, serde_json::json!({ "rank": { "eq": 0 }, "kind": { "eq": "draft" } }));
    assert!(!per_row, "small conditions are listed");
    assert_eq!(rows, expected(|i| i % 100 == 0));

    let (rows, _) =
        candidates(&fx, serde_json::json!({ "rank": { "eq": 999 }, "kind": { "eq": "post" } }));
    assert!(rows.is_empty());

    let (rows, _) =
        candidates(&fx, serde_json::json!({ "rank": { "lt": 3 }, "kind": { "eq": "post" } }));
    assert_eq!(rows, expected(|i| i % 50 < 3 && kind(i) == "post"));
}
