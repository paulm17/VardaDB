# Planner Benchmark Baselines & Regression Rules

Criterion regression suite for the query-planner pipeline, implementing the
spec's §Benchmark And Regression Plan (`query_planner.md`). Workloads run
against the production-scale ArchonDB copy in `varda_db_data/archondb.db`
(34.4M KV rows; Verse=76,373 / Chapter=1,791 / Chunk=25,001).

## Usage

```sh
# capture / refresh the baseline
cargo bench --bench planner_bench -- --save-baseline main

# compare current tree against baseline (read the output: Criterion exits 0
# even when it reports regressions)
cargo bench --bench planner_bench -- --baseline main

# single scenario
cargo bench --bench planner_bench -- 09_count/verses_filtered_pipeline
```

HTML reports land in `target/criterion/report/index.html`.

The suite needs `varda_db_data/archondb.db` (git-ignored) and the schema in
`benches/fixtures/archondb_schema.graphql`; it skips if either is missing.

## Workload map (spec → scenario)

| Spec workload | Scenario | Notes |
|---|---|---|
| 1 full scan | `01_full_scan/verse_unfiltered` | 76k rows streamed through FullTypeScan |
| 2 unique get | `02_unique_get/{book,language}_by_code` | unique-index point lookup |
| 3 ordered scan+first | `03_ordered_scan_first/chapter_number_asc_first10` | ordered-index probe path |
| 4 nested relation LOW | `04_nested_relation_low/translation_chapters_number_eq` | legacy log.txt context: Chapter ~2590 ms |
| 5 nested relation MED | `05_nested_relation_wide/chapter_verses_number_eq` | wide parent set; log.txt Verse ~7780 ms |
| 6 text search | `06_text_search/chunk_text_alloftext` | FTS tables EMPTY in this dataset (archon indexed externally via tantivy) — measures empty-index no-op path only |
| 7 vector search | see `search_bench` | `Storage::search_vectors` is non-namespaced; archon vectors live in unreadable side-files |
| 8 edge fanout | `08_edge_fetch/chapter_to_verses` | resolve_list inverse-edge fetch (~42 rows avg) |
| 9 counts | `09_count/*` | prefix fast path vs filtered pipeline (`chapters_filtered_pipeline` uses `number ge 15`) |
| 10 aggregation | `10_aggregate/sum_chapter_number` | HashAggregateOperator over FullTypeScan |
| e2e | `11_graphql_e2e/nested_translation_chapters_verses` | GraphQL surface incl. dynamic-schema overhead; fetches verses and checks for errors before timing |

Values used in filters are discovered from the live database at setup so every
scenario hits representative data.

**Dataset gotcha**: chapter numbers repeat per translation (each of the 91
translations numbers its chapters from 1), so high thresholds like
`number gt 1380` match nothing and hit the planner's ordered-index empty-probe
path (~5 µs) rather than the scan+residual pipeline. Filtered-count scenarios
deliberately use small thresholds to exercise real row evaluation.

## Regression rules (from spec §Benchmark And Regression Plan)

1. **Any scenario** whose median regresses **>30%** vs the saved baseline
   fails the review gate.
2. **Cold-path scenarios** (first scenario in each group, OS page-cache
   dependent: `verse_unfiltered`, `chapter_to_verses`) tolerate up to **2×**
   jitter before counting as regressions.
3. Parity suites (`cargo test`) always gate independently of bench numbers —
   a correctness regression blocks regardless of timing.
4. Historical pre-planner baselines (log.txt: Chapter ~2590 ms / Verse
   ~7780 ms candidate time) are context only — different hardware/run, not
   comparable to these absolute numbers.

## Reference numbers (initial capture, release profile)

See `docs/bench_results.md` for the one-shot absolute-timing table captured
with `examples/archon_bench.rs`; criterion medians from this suite are the
authoritative regression reference going forward.

## Baseline medians, 2026-12-31

Apple M1 Pro, rustc 1.94.1, load average ~18 (not an idle machine). Saved
Criterion baselines live in the git-ignored `target/criterion` and are lost on
`cargo clean`; this table is the durable copy. An immediate shorter rerun
stayed within ~6.5% on every scenario; `11_graphql_e2e` was changed and
re-recorded after that rerun, so it was not part of the check in its current form.

| Scenario | Median |
|---|---:|
| `01_full_scan/verse_unfiltered` | 9.53 ms |
| `02_unique_get/book_by_code` | 9.24 µs |
| `02_unique_get/language_by_code` | 9.27 µs |
| `03_ordered_scan_first/chapter_number_asc_first10` | 315.6 µs |
| `04_nested_relation_low/translation_chapters_number_eq` | 667.7 µs |
| `05_nested_relation_wide/chapter_verses_number_eq` | 13.43 ms |
| `06_text_search/chunk_text_alloftext` (empty index) | 14.93 µs |
| `08_edge_fetch/chapter_to_verses` | 11.80 µs |
| `09_count/chapters_fast_path` | 35.86 µs |
| `09_count/verses_fast_path` | 1.52 ms |
| `09_count/chapters_filtered_pipeline` | 1.68 ms |
| `10_aggregate/sum_chapter_number` | 4.44 ms |
| `11_graphql_e2e/nested_translation_chapters_verses` | 482.9 µs |

## Search suite (`search_bench`)

ArchonDB's search indexes are empty, so search is measured separately by
`benches/search_bench.rs`. It generates a deterministic corpus in a temp
directory (10,000 `Doc` + 10,000 `Note` rows with 40-word bodies, and 10,000
1024-dim vectors) and needs no external data. Results are checked against known
answers before timing. A run takes about 75 seconds.

```sh
cargo bench --bench search_bench -- --save-baseline main
cargo bench --bench search_bench -- --baseline main
```

Medians, 2026-12-31, same machine and load as above. An immediate rerun stayed
within ~3.5% on every scenario.

| Scenario | Median |
|---|---:|
| `text/common_first10` (5,000 matches) | 7.56 ms |
| `text/rare_first10` (50 matches) | 116 µs |
| `text/all_terms_first10` | 2.19 ms |
| `text/any_term_first10` | 1.79 ms |
| `text/filter_10pct_first10` | 16.1 ms (24.0 ms before the filter fix below) |
| `text/filter_90pct_first10` | 25.8 ms (220.8 ms before the filter fix below) |
| `text/common_count` | 10.7 ms |
| `vector/knn_10` | 9.93 ms |
| `vector/knn_100` | 10.6 ms |
| `hybrid/rare_k10` | 11.3 ms |
| `search_graphql/text_filter_10pct` | 17.0 ms (24.3 ms before the filter fix below) |
| `search_graphql/hybrid_k10` | 11.6 ms |
| `write/create_indexed_at_20k` | 324 µs (8.13 ms before the lookup fix below) |
| `write/bulk_1000_indexed` (1,000 records per batch) | 99 ms |

Known costs these numbers expose:

- **Text searches without a page size stop at 10,000 matches**, so a count over
  more matching rows reports 10,000.
- **Text search with a filter** picks a strategy per query. Naming each filtered
  row in the FTS query costs ~45 µs per row; reading ranked matches and keeping
  the filtered ones costs ~2 µs per match. The second is used unless matches
  outnumber filtered rows by more than 20 to 1. It still reads every match, as
  the planner does not pass the page size down to a filtered text search.
- **Indexing a trigram field** still scans the whole FTS table once per write to
  find old rows by `uid`. `term` and `fulltext` fields look them up through the
  `fts_scope_*` tables instead, once that migration is complete.

## Semi-join nested-filter cutover

Nested relation filters are planned as semi-joins: the child subplan (source
narrowing + child residual filter) executes once and inverse-expands the
matching parents; the matching `Relation` conjunct is elided from the
row-level residual (`strip_consumed_relations` in `planner.rs`). Measured
impact vs the pre-semi-join baseline on this dataset:

| Scenario | Before | After | Δ |
|---|---:|---:|---|
| `04_nested_relation_low` | ~1.92 ms | ~705 µs | −63% |
| `05_nested_relation_wide` | ~45.4 ms | ~14.6 ms | −68% |

Soundness: the expansion verifies every child against the full nested map
(legacy `check_condition` parity) and returns exactly the parents owning a
matching child — identical to legacy candidate narrowing followed by residual
verification of that candidate set. Predicates under `Or`/`Not` and edges
without inverse metadata keep the residual walk. Baseline `main` was refreshed
at this commit.
