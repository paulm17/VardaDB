use serde_json::Value;
use std::sync::Arc;
use tempfile::tempdir;
use vardadb::bridge::sqlite_resolver::SqliteResolver;
use vardadb::engine::schema::Schema;
use vardadb::storage::backend::Storage;

#[tokio::test(flavor = "multi_thread")]
async fn test_text_search() {
    let dir = tempdir().unwrap();
    let storage = Arc::new(Storage::new(dir.path(), None).unwrap());

    // 1. Define Schema with @search
    let sdl = "
        type Post {
            id: ID
            title: String @search(by: [term, fulltext])
            content: String @search(by: [term, fulltext])
        }
    ";
    let schema = Schema::load_from_sdl(sdl).expect("Failed to load schema");
    let resolver = Box::new(SqliteResolver::new(storage.clone(), "default"));

    // 2. Create Posts
    let posts = vec![
        ("Rust is great", "Rust is a systems programming language"),
        ("Python is easy", "Python is great for scripting"),
        ("GraphQL vs REST", "GraphQL allows fetching specific data"),
        (
            "Rust and GraphQL",
            "Using Rust with AsyncGraphQL is powerful",
        ),
    ];

    for (title, content) in posts {
        let mutation = format!(
            "mutation {{ createPost(input: {{title: \"{}\", content: \"{}\"}}) {{ title }} }}",
            title, content
        );
        schema
            .execute_with_resolver(&mutation, resolver.clone())
            .await;
    }

    // 3. Search: allofterms "Rust GraphQL" (Should match "Rust and GraphQL")
    // "Rust is great" -> has "Rust", no "GraphQL"
    let query_all = "
        query {
            queryPost(filter: {title: {allofterms: \"Rust GraphQL\"}}) {
                title
            }
        }
    ";
    let res_all_json = schema
        .execute_with_resolver(query_all, resolver.clone())
        .await;
    let res_all: Value = serde_json::from_str(&res_all_json).unwrap();
    let posts_all = res_all["data"]["queryPost"]
        .as_array()
        .expect("Expected array");
    assert_eq!(posts_all.len(), 1);
    assert_eq!(posts_all[0]["title"], "Rust and GraphQL");

    // 4. Search: anyofterms "Python Rust" (Should match 1, 2, 4)
    let query_any = "
        query {
            queryPost(filter: {title: {anyofterms: \"Python Rust\"}}) {
                title
            }
        }
    ";
    let res_any_json = schema
        .execute_with_resolver(query_any, resolver.clone())
        .await;
    let res_any: Value = serde_json::from_str(&res_any_json).unwrap();
    let posts_any = res_any["data"]["queryPost"]
        .as_array()
        .expect("Expected array");
    assert_eq!(posts_any.len(), 3); // "Rust is great", "Python is easy", "Rust and GraphQL"

    // 5. Verify Content Search with Stemming (Using alloftext)
    // "scripting" -> stemmed to "script"
    // "scripted" -> stemmed to "script"
    // "scripts" -> stemmed to "script"
    // allofterms (strict) should FAIL if query is "scripting" but index was stemmed?
    // Wait, if index was built with "term" (unstemmed), then "scripting" is stored as "scripting".
    // Query "scripting" -> matches "scripting".

    // Let's test Strict Parity:
    // Insert "running"
    // allofterms "run" -> Should FAIL (strict)
    // alloftext "run" -> Should PASS (stemmed)

    let run_mut = "mutation { createPost(input: {title: \"Runner\", content: \"I am running fast\"}) { uid } }";
    schema
        .execute_with_resolver(run_mut, resolver.clone())
        .await;

    // Strict Term Search
    let query_run_strict = "
        query {
            queryPost(filter: {content: {allofterms: \"run\"}}) {
                title
            }
        }
    ";
    let res_run_strict = schema
        .execute_with_resolver(query_run_strict, resolver.clone())
        .await;
    let res_run_strict_val: Value = serde_json::from_str(&res_run_strict).unwrap();
    let posts_run_strict = res_run_strict_val["data"]["queryPost"].as_array().unwrap();
    assert_eq!(
        posts_run_strict.len(),
        0,
        "Strict search 'run' should NOT match 'running'"
    );

    // Stemmed Fulltext Search
    let query_run_stemmed = "
        query {
            queryPost(filter: {content: {alloftext: \"run\"}}) {
                title
            }
        }
    ";
    let res_run_stemmed = schema
        .execute_with_resolver(query_run_stemmed, resolver.clone())
        .await;
    let res_run_stemmed_val: Value = serde_json::from_str(&res_run_stemmed).unwrap();
    let posts_run_stemmed = res_run_stemmed_val["data"]["queryPost"].as_array().unwrap();
    assert_eq!(
        posts_run_stemmed.len(),
        1,
        "Stemmed search 'run' SHOULD match 'running'"
    );
    assert_eq!(posts_run_stemmed[0]["title"], "Runner");

    // 6. Verify Update (Index update)
    // Update "Python is easy" -> "Javascript is weird"
    // Search "Python" -> Should be empty
    // Search "Javascript" -> Should be found

    // Find ID first... simplifying test, assume single update by unique logic if needed,
    // but here we just need to ensure indices update.
    // Let's create a new node and update it.
    let create_mut_id =
        "mutation { createPost(input: {title: \"Temp\", content: \"Old\"}) { uid } }";
    let res_create = schema
        .execute_with_resolver(create_mut_id, resolver.clone())
        .await;
    let res_create_val: Value = serde_json::from_str(&res_create).unwrap();
    let uid_str = res_create_val["data"]["createPost"]["uid"]
        .as_str()
        .unwrap();

    let update_mut = format!(
        "mutation {{ updatePost(uid: \"{}\", input: {{title: \"Temp\", content: \"New\"}}) }}",
        uid_str
    );
    schema
        .execute_with_resolver(&update_mut, resolver.clone())
        .await;

    // Search "Old" -> 0
    let query_old = "
        query {
            queryPost(filter: {content: {allofterms: \"Old\"}}) {
                title
            }
        }
    ";
    let res_old = schema
        .execute_with_resolver(query_old, resolver.clone())
        .await;
    let res_old_val: Value = serde_json::from_str(&res_old).unwrap();
    assert_eq!(
        res_old_val["data"]["queryPost"].as_array().unwrap().len(),
        0
    );

    // Search "New" -> 1
    let query_new = "
        query {
            queryPost(filter: {content: {allofterms: \"New\"}}) {
                title
            }
        }
    ";
    let res_new = schema
        .execute_with_resolver(query_new, resolver.clone())
        .await;
    let res_new_val: Value = serde_json::from_str(&res_new).unwrap();
    assert_eq!(
        res_new_val["data"]["queryPost"].as_array().unwrap().len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn text_search_update_removes_all_legacy_duplicate_scope_rows() {
    let dir = tempfile::tempdir().unwrap();
    let storage = std::sync::Arc::new(Storage::new(dir.path(), None).unwrap());
    let schema = Schema::load_from_sdl("type Post { title: String @search(by: [term]) }").unwrap();
    let resolver = Box::new(SqliteResolver::new(storage.clone(), "default"));

    let created = schema
        .execute_with_resolver(
            r#"mutation { createPost(input: {title: "original"}) { uid } }"#,
            resolver.clone(),
        )
        .await;
    let created: Value = serde_json::from_str(&created).unwrap();
    let uid = created["data"]["createPost"]["uid"]
        .as_str()
        .unwrap()
        .parse::<u64>()
        .unwrap();

    // Simulate a legacy duplicate source row and the corresponding row that
    // the resumable mirror migration would have copied.
    let backend = storage.backends.get("default").unwrap().clone();
    backend
        .with_writer(|conn| {
            conn.execute(
                "INSERT INTO fts_term_data(uid, field, text_content) VALUES (?1, 'title', 'stale')",
                rusqlite::params![uid as i64],
            )?;
            let rowid: i64 = conn.query_row(
                "SELECT rowid FROM fts_term_data WHERE uid = ?1 AND field = 'title' ORDER BY rowid DESC LIMIT 1",
                rusqlite::params![uid as i64],
                |row| row.get(0),
            )?;
            conn.execute(
                "INSERT INTO fts_scope_term_data(rowid, uid, field, text_content) VALUES (?1, ?2, 'title', 'stale')",
                rusqlite::params![rowid, format!("u{}", uid)],
            )?;
            Ok(())
        })
        .unwrap();

    schema
        .execute_with_resolver(
            &format!(
                "mutation {{ updatePost(uid: \"{}\", input: {{title: \"fresh\"}}) }}",
                uid
            ),
            resolver.clone(),
        )
        .await;

    let stale = schema
        .execute_with_resolver(
            r#"query { queryPost(filter: {title: {allofterms: "stale"}}) { uid } }"#,
            resolver.clone(),
        )
        .await;
    let stale: Value = serde_json::from_str(&stale).unwrap();
    assert_eq!(stale["data"]["queryPost"].as_array().unwrap().len(), 0);
    let fresh = schema
        .execute_with_resolver(
            r#"query { queryPost(filter: {title: {allofterms: "fresh"}}) { uid } }"#,
            resolver,
        )
        .await;
    let fresh: Value = serde_json::from_str(&fresh).unwrap();
    assert_eq!(fresh["data"]["queryPost"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn text_search_intersects_indexed_constraints_before_pagination() {
    let dir = tempfile::tempdir().unwrap();
    let storage = std::sync::Arc::new(Storage::new(dir.path(), None).unwrap());
    let schema = Schema::load_from_sdl(
        r##"
        type Post {
            title: String @search(by: [term])
            status: String
        }
        "##,
    )
    .unwrap();
    let resolver = Box::new(SqliteResolver::new(storage, "default"));

    for i in 0..12 {
        let status = if i == 11 { "published" } else { "draft" };
        let mutation = format!(
            "mutation {{ createPost(input: {{title: \"needle\", status: \"{}\"}}) {{ title }} }}",
            status
        );
        schema
            .execute_with_resolver(&mutation, resolver.clone())
            .await;
    }

    let response = schema
        .execute_with_resolver(
            r#"query {
                queryPost(
                    filter: { title: { allofterms: "needle" }, status: { eq: "published" } }
                    first: 1
                ) { title status }
            }"#,
            resolver.clone(),
        )
        .await;
    let json: Value = serde_json::from_str(&response).unwrap();
    let rows = json["data"]["queryPost"].as_array().unwrap();
    assert_eq!(
        rows.len(),
        1,
        "indexed text + structured filter must not overfetch a fixed prefix: {json}"
    );
    assert_eq!(rows[0]["status"], "published");
}

#[tokio::test(flavor = "multi_thread")]
async fn text_search_scopes_type_before_rank_limit() {
    let dir = tempfile::tempdir().unwrap();
    let storage = std::sync::Arc::new(Storage::new(dir.path(), None).unwrap());
    let schema = Schema::load_from_sdl(
        "
        type Post { title: String @search(by: [term]) }
        type Article { title: String @search(by: [term]) }
        ",
    )
    .unwrap();
    let resolver = Box::new(SqliteResolver::new(storage, "default"));

    // FTS tables are shared across GraphQL types. Populate enough rows of a
    // different type to exhaust the old global BM25 LIMIT before the Post row.
    for _ in 0..20 {
        schema
            .execute_with_resolver(
                r#"mutation { createArticle(input: { title: "needle" }) { title } }"#,
                resolver.clone(),
            )
            .await;
    }
    schema
        .execute_with_resolver(
            r#"mutation { createPost(input: { title: "needle" }) { title } }"#,
            resolver.clone(),
        )
        .await;
    schema
        .execute_with_resolver(
            r#"mutation { createPost(input: { title: "needle needle" }) { title } }"#,
            resolver.clone(),
        )
        .await;

    let response = schema
        .execute_with_resolver(
            r#"query { queryPost(filter: { title: { allofterms: "needle" } }, first: 1) { title } }"#,
            resolver.clone(),
        )
        .await;
    let json: Value = serde_json::from_str(&response).unwrap();
    let rows = json["data"]["queryPost"].as_array().unwrap();
    assert_eq!(
        rows.len(),
        1,
        "type scoping must happen before the ranked limit: {json}"
    );

    // The type filter must remain before pagination for a multi-row page too:
    // both Post matches are returned despite the larger Article prefix, with
    // each query variant's BM25 order retained and no global FTS page cap.
    let response = schema
        .execute_with_resolver(
            r#"query { queryPost(filter: { title: { allofterms: "needle" } }, first: 2) { title } }"#,
            resolver.clone(),
        )
        .await;
    let json: Value = serde_json::from_str(&response).unwrap();
    let rows = json["data"]["queryPost"].as_array().unwrap();
    assert_eq!(
        rows.len(),
        2,
        "typed top-k must not be exhausted by other types: {json}"
    );
    assert_eq!(rows[0]["title"], "needle needle");
    assert_eq!(rows[1]["title"], "needle");
}

#[tokio::test(flavor = "multi_thread")]
async fn text_search_type_index_is_backfilled_before_attach_and_rebind() {
    let source_dir = tempfile::tempdir().unwrap();
    let target_dir = tempfile::tempdir().unwrap();
    let attach_path = source_dir.path().join("attached-legacy.db");
    let rebind_path = source_dir.path().join("rebind-legacy.db");
    let schema = Schema::load_from_sdl(
        "type Post { title: String @search(by: [term]) }",
    )
    .unwrap();

    {
        let storage = std::sync::Arc::new(Storage::new(source_dir.path(), None).unwrap());
        storage
            .create_database_with_path("attached", Some(attach_path.display().to_string()))
            .unwrap();
        storage
            .create_database_with_path("rebind", Some(rebind_path.display().to_string()))
            .unwrap();
        for database in ["attached", "rebind"] {
            let resolver = Box::new(SqliteResolver::new(storage.clone(), database));
            schema
                .execute_with_resolver(
                    r#"mutation { createPost(input: { title: "legacy needle" }) { uid } }"#,
                    resolver,
                )
                .await;
        }
        storage.flush().unwrap();
    }

    // Simulate a pre-migration file: the FTS and KV type indexes remain, but
    // the relational side-index and its migration marker are absent and must
    // be recreated/backfilled by the attach/rebind lifecycle path itself.
    for path in [&attach_path, &rebind_path] {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(
            "DROP TABLE IF EXISTS node_types;
             DROP TABLE IF EXISTS node_type_index_migrations",
        )
        .unwrap();
    }

    let storage = std::sync::Arc::new(Storage::new(target_dir.path(), None).unwrap());
    storage
        .create_database_with_path("attached", Some(attach_path.display().to_string()))
        .unwrap();
    storage.create_database("rebind").unwrap();
    storage
        .update_db_path("rebind", &rebind_path.display().to_string())
        .unwrap();

    for database in ["attached", "rebind"] {
        let resolver = Box::new(SqliteResolver::new(storage.clone(), database));
        let response = schema
            .execute_with_resolver(
                r#"query { queryPost(filter: { title: { allofterms: "legacy needle" } }) { title } }"#,
                resolver,
            )
            .await;
        let json: Value = serde_json::from_str(&response).unwrap();
        let rows = json["data"]["queryPost"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "legacy type index was not backfilled: {json}");
    }
}

#[test]
fn typed_search_propagates_missing_type_index_worker() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(Storage::new(dir.path(), None).unwrap());
    let backend = storage.backends.get("default").unwrap().clone();
    backend.wait_for_node_type_index("default_main").unwrap();
    backend
        .with_writer(|conn| {
            conn.execute(
                "UPDATE node_type_index_migrations SET complete = 0 WHERE main_table = 'default_main'",
                [],
            )?;
            Ok(())
        })
        .unwrap();

    let resolver = SqliteResolver::new(storage, "default");
    let error = resolver
        .search_text_bm25_for_type("needle", "title", "term", "Post", 2, true)
        .expect_err("missing migration worker must not look like no matches");
    assert!(error.to_string().contains("typed text search unavailable"));
}

#[tokio::test(flavor = "multi_thread")]
async fn graphql_typed_search_and_count_expose_missing_type_index() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(Storage::new(dir.path(), None).unwrap());
    let backend = storage.backends.get("default").unwrap().clone();
    backend.wait_for_node_type_index("default_main").unwrap();
    backend
        .with_writer(|conn| {
            conn.execute(
                "UPDATE node_type_index_migrations SET complete = 0 WHERE main_table = 'default_main'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let schema = Schema::load_from_sdl(
        "type Post { title: String @search(by: [term]) }",
    )
    .unwrap();
    let resolver = Box::new(SqliteResolver::new(storage, "default"));
    let response = schema
        .execute_with_resolver(
            r#"query {
                queryPost(filter: { title: { allofterms: "needle" } }) { title }
                countPost(filter: { title: { allofterms: "needle" } })
                aggregatePost(filter: { title: { allofterms: "needle" } }, groupBy: "title") {
                    value
                    count
                }
            }"#,
            resolver.clone(),
        )
        .await;
    let json: Value = serde_json::from_str(&response).unwrap();
    assert!(
        json["errors"].as_array().is_some_and(|errors| !errors.is_empty()),
        "migration failure must be a GraphQL error, not empty data: {json}"
    );

    let aggregate_response = schema
        .execute_with_resolver(
            r#"query {
                aggregatePost(filter: { title: { allofterms: "needle" } }, groupBy: "title") {
                    value
                    count
                }
            }"#,
            resolver,
        )
        .await;
    let aggregate_json: Value = serde_json::from_str(&aggregate_response).unwrap();
    assert!(
        aggregate_json["errors"]
            .as_array()
            .is_some_and(|errors| !errors.is_empty()),
        "aggregate migration failure must be a GraphQL error: {aggregate_json}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn text_search_equal_scores_use_uid_tie_break_for_pagination() {
    let dir = tempfile::tempdir().unwrap();
    let storage = std::sync::Arc::new(Storage::new(dir.path(), None).unwrap());
    let schema = Schema::load_from_sdl(
        "type Post { title: String @search(by: [term]) }",
    )
    .unwrap();
    let resolver = Box::new(SqliteResolver::new(storage, "default"));
    schema
        .execute_with_resolver(
            r#"mutation { createPost(input: { title: "same score" }) { uid } }"#,
            resolver.clone(),
        )
        .await;
    schema
        .execute_with_resolver(
            r#"mutation { createPost(input: { title: "same score" }) { uid } }"#,
            resolver.clone(),
        )
        .await;

    let response = schema
        .execute_with_resolver(
            r#"query { queryPost(filter: { title: { allofterms: "same score" } }, first: 2) { uid } }"#,
            resolver.clone(),
        )
        .await;
    let json: Value = serde_json::from_str(&response).unwrap();
    let rows = json["data"]["queryPost"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "both equal-score rows should be present: {json}");
    let first_uid = rows[0]["uid"].as_str().unwrap().to_string();
    let second_uid = rows[1]["uid"].as_str().unwrap().to_string();
    assert!(first_uid < second_uid, "equal BM25 rows must tie-break by UID");

    let response = schema
        .execute_with_resolver(
            r#"query { queryPost(filter: { title: { allofterms: "same score" } }, first: 1, offset: 1) { uid } }"#,
            resolver,
        )
        .await;
    let json: Value = serde_json::from_str(&response).unwrap();
    let rows = json["data"]["queryPost"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "offset page should contain the second tie row: {json}");
    assert_eq!(rows[0]["uid"], second_uid);
}

#[tokio::test(flavor = "multi_thread")]
async fn text_search_equal_scores_order_u64_uids_across_signed_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let storage = std::sync::Arc::new(Storage::new(dir.path(), None).unwrap());
    let schema = Schema::load_from_sdl(
        "type Post { title: String @search(by: [term]) }",
    )
    .unwrap();
    let resolver = SqliteResolver::new(storage, "default");
    let mut search_fields = std::collections::HashMap::new();
    search_fields.insert("title".to_string(), vec!["term".to_string()]);
    let low_uid = i64::MAX as u64 - 1;
    let high_uid = i64::MAX as u64 + 1;
    for uid in [high_uid, low_uid] {
        resolver
            .create_node_internal(
                "Post",
                uid,
                std::collections::HashMap::from([(
                    "title".to_string(),
                    serde_json::json!("boundary tie"),
                )]),
                &[],
                &[],
                &search_fields,
                vardadb::realtime::bus::MutationSource::Local,
                None,
            )
            .unwrap();
    }

    let response = schema
        .execute_with_resolver(
            r#"query { queryPost(filter: { title: { allofterms: "boundary tie" } }, first: 2) { uid } }"#,
            Box::new(resolver.clone()),
        )
        .await;
    let json: Value = serde_json::from_str(&response).unwrap();
    let rows = json["data"]["queryPost"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "both boundary IDs should match: {json}");
    assert_eq!(rows[0]["uid"], low_uid.to_string());
    assert_eq!(rows[1]["uid"], high_uid.to_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn text_scope_does_not_rewrite_logical_filter_branches() {
    let dir = tempfile::tempdir().unwrap();
    let storage = std::sync::Arc::new(Storage::new(dir.path(), None).unwrap());
    let schema = Schema::load_from_sdl(
        "
        type Post {
            title: String @search(by: [term])
            status: String
        }
        ",
    )
    .unwrap();
    let resolver = Box::new(SqliteResolver::new(storage, "default"));

    for status in ["published", "featured", "draft"] {
        let mutation = format!(
            "mutation {{ createPost(input: {{title: \"needle\", status: \"{}\"}}) {{ title }} }}",
            status
        );
        schema
            .execute_with_resolver(&mutation, resolver.clone())
            .await;
    }

    // The OR branch is deliberately left on residual evaluation. Treating it
    // as an AND constraint would incorrectly discard one of the two matches.
    let response = schema
        .execute_with_resolver(
            r#"query {
                queryPost(
                    filter: {
                        title: { allofterms: "needle" }
                        or: [{ status: { eq: "published" } }, { status: { eq: "featured" } }]
                    }
                ) { status }
            }"#,
            resolver,
        )
        .await;
    let json: Value = serde_json::from_str(&response).unwrap();
    let rows = json["data"]["queryPost"].as_array().unwrap();
    assert_eq!(
        rows.len(),
        2,
        "logical filter branches must retain OR semantics: {json}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn text_search_scopes_inverse_relation_constraints_before_pagination() {
    let dir = tempfile::tempdir().unwrap();
    let storage = std::sync::Arc::new(Storage::new(dir.path(), None).unwrap());
    let schema = Schema::load_from_sdl(
        r##"
        directive @hasInverse(field: String!) on FIELD_DEFINITION
        type Tag {
            name: String
            posts: [Post] @hasInverse(field: "tag")
        }
        type Post {
            title: String @search(by: [term])
            tag: Tag @hasInverse(field: "posts")
        }
        "##,
    )
    .unwrap();
    let resolver = Box::new(SqliteResolver::new(storage, "default"));

    let target_tag = schema
        .execute_with_resolver(
            r#"mutation { createTag(input: { name: "target" }) { uid } }"#,
            resolver.clone(),
        )
        .await;
    let target_uid = serde_json::from_str::<Value>(&target_tag).unwrap()["data"]["createTag"]
        ["uid"]
        .as_str()
        .unwrap()
        .to_string();
    let other_tag = schema
        .execute_with_resolver(
            r#"mutation { createTag(input: { name: "other" }) { uid } }"#,
            resolver.clone(),
        )
        .await;
    let other_uid = serde_json::from_str::<Value>(&other_tag).unwrap()["data"]["createTag"]["uid"]
        .as_str()
        .unwrap()
        .to_string();

    // Insert distractors first so a fixed text overfetch prefix cannot reach
    // the matching post whose inverse relation is added last.
    for _ in 0..12 {
        let mutation = format!(
            "mutation {{ createPost(input: {{ title: \"needle\", tag: {{ uid: \"{}\" }} }}) {{ uid }} }}",
            other_uid
        );
        schema
            .execute_with_resolver(&mutation, resolver.clone())
            .await;
    }
    let mutation = format!(
        "mutation {{ createPost(input: {{ title: \"needle\", tag: {{ uid: \"{}\" }} }}) {{ uid }} }}",
        target_uid
    );
    schema
        .execute_with_resolver(&mutation, resolver.clone())
        .await;

    let response = schema
        .execute_with_resolver(
            r#"query {
                queryPost(
                    filter: {
                        title: { allofterms: "needle" }
                        tag: { name: { eq: "target" } }
                    }
                    first: 1
                ) { title }
            }"#,
            resolver,
        )
        .await;
    let json: Value = serde_json::from_str(&response).unwrap();
    let rows = json["data"]["queryPost"].as_array().unwrap();
    assert_eq!(
        rows.len(),
        1,
        "inverse relation candidate must be applied before text pagination: {json}"
    );
}

/// Replacing and deleting text must leave no stale index rows behind, for
/// every strategy, whether or not the scoped mirror has finished migrating.
#[tokio::test(flavor = "multi_thread")]
async fn text_index_rewrites_leave_no_stale_rows() {
    use vardadb::engine::resolver::Resolver;

    const TABLES: [(&str, &str); 3] = [
        ("fts_data", "fts_scope_data"),
        ("fts_term_data", "fts_scope_term_data"),
        ("fts_trigram_data", "fts_scope_trigram_data"),
    ];

    for mirror_complete in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let storage = std::sync::Arc::new(Storage::new(dir.path(), None).unwrap());
        let backend = storage.backends.get("default").unwrap().clone();
        backend.wait_for_fts_scope_index().unwrap();
        let resolver = SqliteResolver::new(storage.clone(), "default");
        let search_fields = std::collections::HashMap::from([(
            "title".to_string(),
            vec!["fulltext".to_string(), "term".to_string(), "trigram".to_string()],
        )]);
        let title = |text: &str| {
            std::collections::HashMap::from([(
                "title".to_string(),
                async_graphql::Value::String(text.to_string()),
            )])
        };
        let texts = |table: &str| -> Vec<String> {
            let conn = backend.get_reader().unwrap();
            let rows = conn
                .prepare(&format!("SELECT text_content FROM {table} ORDER BY text_content"))
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<Vec<String>, _>>()
                .unwrap();
            backend.return_reader(conn);
            rows
        };

        let uid = resolver
            .create_node("Post", title("original"), &[], &[], &search_fields, None)
            .unwrap();
        resolver
            .create_node("Post", title("untouched"), &[], &[], &search_fields, None)
            .unwrap();

        if !mirror_complete {
            // A legacy database part-way through migration: the source rows
            // exist but have not been copied to the mirror yet.
            backend
                .with_writer(|conn| {
                    conn.execute("UPDATE fts_scope_index_migrations SET complete = 0", [])?;
                    for (_, mirror) in TABLES {
                        conn.execute(&format!("DELETE FROM {mirror}"), [])?;
                    }
                    Ok(())
                })
                .unwrap();
        }

        resolver
            .update_node("Post", uid, title("fresh"), &[], &[], &search_fields, None)
            .unwrap();
        for (source, mirror) in TABLES {
            assert_eq!(
                texts(source),
                ["fresh", "untouched"],
                "{source}, mirror_complete={mirror_complete}"
            );
            let expected: &[&str] = if mirror_complete {
                &["fresh", "untouched"]
            } else {
                &["fresh"]
            };
            assert_eq!(texts(mirror), expected, "{mirror}");
        }
    }
}

/// Searching within a candidate set must return exactly the candidates that a
/// plain search finds, with matching relevance, whichever strategy is used.
#[tokio::test(flavor = "multi_thread")]
async fn candidate_scoped_search_matches_plain_search() {
    use std::collections::{HashMap, HashSet};
    use vardadb::engine::resolver::Resolver;
    use vardadb::query_planner::ir::EntityId;

    const ROWS: usize = 1_200;
    let dir = tempfile::tempdir().unwrap();
    let storage = std::sync::Arc::new(Storage::new(dir.path(), None).unwrap());
    let resolver = SqliteResolver::new(storage, "default");
    let search_fields = HashMap::from([("title".to_string(), vec!["fulltext".to_string()])]);
    let uids: Vec<u64> = (0..ROWS)
        .map(|i| {
            // Varying term counts and lengths give a spread of scores and ties.
            let mut text = format!("filler{} ", i % 7).repeat(1 + i % 5);
            text.push_str(&"common ".repeat(1 + i % 3));
            if i % 100 == 0 {
                text.push_str("scarce");
            }
            let fields =
                HashMap::from([("title".to_string(), async_graphql::Value::String(text))]);
            resolver
                .create_node("Post", fields, &[], &[], &search_fields, None)
                .unwrap()
        })
        .collect();

    // "common" matches every row, so 3 and 40 candidates name the UIDs while
    // the larger sets, and every "scarce" search, filter the ranked matches.
    for term in ["common", "scarce"] {
        let plain = resolver.search_text_bm25(term, "title", "fulltext", ROWS, true);
        assert_eq!(plain.len(), if term == "common" { ROWS } else { 12 });
        let plain_scores: HashMap<u64, f64> = plain.iter().copied().collect();

        for step in [1, 2, 30, 400] {
            let ids: Vec<EntityId> = uids.iter().step_by(step).map(|u| EntityId::new(*u)).collect();
            let allowed: HashSet<u64> = ids.iter().map(|id| id.uid).collect();
            let expected: HashSet<u64> =
                plain_scores.keys().copied().filter(|u| allowed.contains(u)).collect();

            let search = |k| {
                resolver
                    .search_text_bm25_for_uids(term, "title", "fulltext", &ids, k, true)
                    .unwrap()
            };
            let all = search(usize::MAX);
            assert_eq!(all.len(), expected.len(), "{term}/{step}: duplicates or misses");
            assert_eq!(all.iter().map(|r| r.0).collect::<HashSet<_>>(), expected);
            for pair in all.windows(2) {
                assert!(
                    pair[0].1 > pair[1].1 || (pair[0].1 == pair[1].1 && pair[0].0 < pair[1].0),
                    "{term}/{step}: not ordered by score then uid"
                );
            }
            for (uid, score) in &all {
                let plain = plain_scores[uid];
                // The UID column adds one token to each mirrored row's length,
                // so scores there are close rather than identical.
                assert!(
                    (score - plain).abs() <= plain.abs() * 0.1 + 1e-9,
                    "{term}/{step}: score {score} vs {plain}"
                );
            }
            assert_eq!(search(5), all[..all.len().min(5)], "{term}/{step}: page differs");
            assert!(search(0).is_empty());
        }
    }
}

/// Paging, sorting and counting must cover every match and only matches.
#[tokio::test(flavor = "multi_thread")]
async fn text_search_pages_sorts_and_counts_every_match() {
    use std::collections::HashMap;
    use vardadb::engine::resolver::Resolver;

    const MATCHES: usize = 300;
    let dir = tempfile::tempdir().unwrap();
    let storage = std::sync::Arc::new(Storage::new(dir.path(), None).unwrap());
    let schema = Schema::load_from_sdl(
        "type Post { title: String @search(by: [term]) status: String rank: String }",
    )
    .unwrap();
    let resolver = SqliteResolver::new(storage, "default");
    let search_fields = HashMap::from([("title".to_string(), vec!["term".to_string()])]);
    let create = |title: &str, status: &str, rank: String| {
        let text = |s: &str| async_graphql::Value::String(s.to_string());
        let fields = HashMap::from([
            ("title".to_string(), text(title)),
            ("status".to_string(), text(status)),
            ("rank".to_string(), text(&rank)),
        ]);
        resolver
            .create_node("Post", fields, &[], &[], &search_fields, None)
            .unwrap()
            .to_string()
    };
    // Equal scores, so relevance order is creation order. "live" is late in
    // that order, so finding it means reading past many rejected matches.
    let uids: Vec<String> = (0..MATCHES)
        .map(|i| {
            let status = if i >= 290 { "live" } else { "old" };
            create("needle", status, format!("{:03}", MATCHES - i))
        })
        .collect();
    create("hay", "live", "000".to_string());

    let run = |args: String| {
        let (schema, resolver) = (&schema, resolver.clone());
        async move {
            let query = format!("{{ queryPost({args}) {{ uid }} }}");
            let response = schema.execute_with_resolver(&query, Box::new(resolver)).await;
            let json: Value = serde_json::from_str(&response).unwrap();
            assert!(json.get("errors").is_none(), "{json}");
            json["data"]["queryPost"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["uid"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    let text = r#"title: { allofterms: "needle" }"#;

    assert_eq!(run(format!("filter: {{ {text} }}")).await, uids, "no page size");
    assert_eq!(
        run(format!("filter: {{ {text} }}, first: 10, offset: 100")).await,
        uids[100..110]
    );
    assert_eq!(
        run(format!("filter: {{ {text} }}, first: 10, after: \"{}\"", uids[199])).await,
        uids[200..210]
    );
    assert!(run(format!("filter: {{ {text} }}, first: 0")).await.is_empty());

    // Indexed equality, and `ne`, which can only be checked row by row.
    for status in [r#"status: { eq: "live" }"#, r#"status: { ne: "old" }"#] {
        assert_eq!(
            run(format!("filter: {{ {text}, {status} }}, first: 5, offset: 2")).await,
            uids[292..297],
            "{status}"
        );
    }

    // Sorting must not bring back rows that do not match the text.
    let mut by_rank = uids.clone();
    by_rank.reverse();
    assert_eq!(
        run(format!("filter: {{ {text} }}, sort: {{ rank: ASC }}")).await,
        by_rank
    );
    assert_eq!(
        run(format!("filter: {{ {text} }}, sort: {{ rank: ASC }}, first: 3, offset: 1")).await,
        by_rank[1..4]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn text_search_counts_past_ten_thousand() {
    use std::collections::HashMap;
    use vardadb::engine::resolver::Resolver;
    use vardadb::server::bulk_ingest::BulkRecord;

    const ROWS: usize = 10_050;
    let dir = tempfile::tempdir().unwrap();
    let storage = std::sync::Arc::new(Storage::new(dir.path(), None).unwrap());
    let schema = Schema::load_from_sdl("type Post { title: String @search(by: [term]) }").unwrap();
    let resolver = SqliteResolver::new(storage, "default");
    let records: Vec<BulkRecord> = (1..=ROWS as u64)
        .map(|uid| BulkRecord {
            type_name: "Post".to_string(),
            uid: Some(uid),
            fields: HashMap::from([("title".to_string(), "needle".into())]),
        })
        .collect();
    resolver
        .batch_create_nodes(&records, &schema.type_metadata)
        .unwrap();
    let terms = async_graphql::indexmap::IndexMap::from([(
        async_graphql::Name::new("allofterms"),
        async_graphql::Value::String("needle".to_string()),
    )]);
    let filter = HashMap::from([("title".to_string(), async_graphql::Value::Object(terms))]);
    assert_eq!(
        resolver.count_nodes("Post", filter, &[], None, &HashMap::new()),
        ROWS
    );
}
