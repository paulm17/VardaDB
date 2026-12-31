//! Pipeline assembly: turns raw GraphQL read arguments into an executable
//! operator tree.
//!
//! This is the Stage 2.1 cutover seam. `scan_nodes_internal` /
//! `count_nodes_internal` are thin dispatchers over [`build_scan_pipeline`] /
//! [`build_count_pipeline`]; every legacy branch (vector, hybrid, text,
//! candidate narrowing, ordered-index fast path) is expressed here as operator
//! composition with observationally identical semantics:
//!
//! - sort overlay probes the order index first and declares its ordering so
//!   the downstream `SortOperator` is eliminated (legacy `sorted_index_scan`
//!   fast path, including "authoritative empty" on success);
//! - absent cursors yield empty for full-scan streams ([`CursorMode::Seek`])
//!   but keep all rows for set-based sources ([`CursorMode::KeepAllIfAbsent`])
//!   — the legacy behaviors;
//! - vector/text results keep relevance/distance order unless explicitly
//!   sorted;
//! - set-based sources emit ascending uids when unsorted.

use std::collections::HashMap;

use async_graphql::Value;

use crate::engine::resolver::QueryTypeMetadata;
use crate::query_planner::ir::{FieldSegment, FilterOp, LogicalFilter};
use crate::query_planner::operators::filter::FilterOperator;
use crate::query_planner::operators::pagination::{
    CursorSkipOperator, GrowingLimitOperator, LimitOperator, OffsetOperator,
};
use crate::query_planner::operators::sort::SortOperator;
use crate::query_planner::operators::source::{
    build_source_tree, HybridSearchScan, MultiTextScan, OrderedIndexScan, ScopedMultiTextScan,
    ScopedTextBM25Scan, TextBM25Scan, VecSource, VectorKNNScan,
};
use crate::query_planner::operators::{ExecContext, ExecOperator, FlowResult};
use crate::query_planner::plan::{CandidatePlan, RawFilterMap};
use crate::query_planner::planner::plan_candidates;
use crate::query_planner::traits::{PlannerRuntime, TextQuerySpec};
use crate::query_planner::{lower_filter_map, lower_sort_map};

/// A fully assembled pipeline plus the metadata the dispatcher needs for
/// metrics/debug logs.
pub struct BuiltPipeline {
    pub root: Box<dyn ExecOperator>,
    /// Access-shape tag for `vardadb_planner_access_total` (legacy strings).
    pub shape: String,
    /// True when the planner narrowed candidates (legacy `used_candidates`).
    pub used_candidates: bool,
    /// The candidate plan when planner-based access was chosen (debug/explain).
    pub plan: Option<CandidatePlan>,
}

fn text_search_op(
    type_name: &str,
    field: &str,
    strategy: &str,
    query: &str,
    require_all: bool,
) -> TextBM25Scan {
    let op = match (strategy, require_all) {
        ("term", true) => FilterOp::AllOfTerms,
        ("term", false) => FilterOp::AnyOfTerms,
        ("fulltext", true) => FilterOp::AllOfText,
        _ => FilterOp::AnyOfText,
    };
    TextBM25Scan::new(type_name, field, op, query)
}

enum BaseSource {
    Search(Box<dyn ExecOperator>, &'static str),
    Planned(CandidatePlan),
    /// Ranked search constrained by one or more independent indexed sources.
    /// The plan is retained for explain/metrics while the ranked source keeps
    /// relevance ordering through the intersection.
    ScopedSearch {
        source: Box<dyn ExecOperator>,
        plan: CandidatePlan,
        shape: &'static str,
    },
}

const TEXT_FILTER_OPS: [&str; 4] = ["allofterms", "anyofterms", "alloftext", "anyoftext"];

/// Remove text predicates from the root filter while retaining independent
/// scalar and relation constraints for candidate planning. Nested relation
/// maps are intentionally preserved; their own planner recursively handles
/// indexed child predicates. Logical groups are cleaned recursively so an
/// `and` containing text plus status can still use the status index.
fn without_text_predicates(filter: &RawFilterMap) -> RawFilterMap {
    fn clean_map(
        map: &async_graphql::indexmap::IndexMap<async_graphql::Name, Value>,
    ) -> Option<Value> {
        let has_operator = map.keys().any(|key| {
            TEXT_FILTER_OPS.contains(&key.as_str())
                || matches!(
                    key.as_str(),
                    "eq" | "ne"
                        | "gt"
                        | "ge"
                        | "lt"
                        | "le"
                        | "in"
                        | "contains"
                        | "between"
                        | "near"
                        | "within"
                        | "intersects"
                )
        });
        if !has_operator {
            return Some(Value::Object(map.clone()));
        }

        let mut cleaned = map.clone();
        for key in TEXT_FILTER_OPS {
            cleaned.shift_remove(key);
        }
        cleaned.shift_remove("boost");
        cleaned.shift_remove("strategy");
        if cleaned.is_empty() {
            None
        } else {
            Some(Value::Object(cleaned))
        }
    }

    fn clean_value(value: &Value) -> Option<Value> {
        let Value::Object(map) = value else {
            return Some(value.clone());
        };
        // Logical groups contain filter objects and are safe to recurse into.
        if map
            .keys()
            .all(|key| matches!(key.as_str(), "and" | "or" | "not"))
        {
            let mut out = map.clone();
            for logical in ["and", "or"] {
                if let Some(Value::List(items)) = map.get(logical) {
                    let kept = items.iter().filter_map(clean_value).collect::<Vec<_>>();
                    if kept.is_empty() {
                        out.shift_remove(logical);
                    } else {
                        out.insert(async_graphql::Name::new(logical), Value::List(kept));
                    }
                }
            }
            if let Some(not) = map.get("not") {
                match clean_value(not) {
                    Some(cleaned) => {
                        out.insert(async_graphql::Name::new("not"), cleaned);
                    }
                    None => {
                        out.shift_remove("not");
                    }
                }
            }
            return (!out.is_empty()).then_some(Value::Object(out));
        }
        clean_map(map)
    }

    filter
        .iter()
        .filter_map(|(field, value)| clean_value(value).map(|value| (field.clone(), value)))
        .collect()
}

/// Scoped intersection is sound only when every text predicate being used as
/// the ranked source is a root-level conjunct. Text nested under `or`/`not`
/// needs branch-aware planning; leave that shape on the existing residual
/// path until such a plan can be constructed without changing semantics.
fn has_nested_logical_text(filter: &RawFilterMap) -> bool {
    fn value_has_text(value: &Value) -> bool {
        if let Value::List(items) = value {
            return items.iter().any(value_has_text);
        }
        let Value::Object(map) = value else {
            return false;
        };
        if map
            .keys()
            .any(|key| TEXT_FILTER_OPS.contains(&key.as_str()))
        {
            return true;
        }
        map.iter().any(|(key, value)| {
            matches!(key.as_str(), "and" | "or" | "not")
                && match value {
                    Value::List(items) => items.iter().any(value_has_text),
                    other => value_has_text(other),
                }
        })
    }

    filter.iter().any(|(field, value)| {
        matches!(field.as_str(), "and" | "or" | "not") && value_has_text(value)
    })
}

/// Highest-boost spec wins; input order (deterministic field/strategy sort)
/// breaks ties.
fn primary_spec(specs: &[TextQuerySpec]) -> &TextQuerySpec {
    specs
        .iter()
        .fold(specs.first().expect("non-empty specs"), |best, s| {
            if s.boost > best.boost {
                s
            } else {
                best
            }
        })
}

/// `k` bounds vector and hybrid searches. Text sources are unlimited here:
/// a fixed cut before residual filters, offsets or counting loses matches.
/// [`GrowingLimitOperator`] keeps single pages cheap instead.
#[allow(clippy::too_many_arguments)]
fn build_base_source(
    db_name: &str,
    type_name: &str,
    filter: &RawFilterMap,
    uniques: &[String],
    metadata: &HashMap<String, QueryTypeMetadata>,
    near_vector: Option<&Vec<f64>>,
    text_specs: &[TextQuerySpec],
    k: usize,
    hybrid_shape: &'static str,
) -> BaseSource {
    let structured_filter = without_text_predicates(filter);
    let scoped_plan = if !text_specs.is_empty()
        && !structured_filter.is_empty()
        && near_vector.is_none()
        && !has_nested_logical_text(filter)
    {
        Some(plan_candidates(
            db_name,
            type_name,
            &structured_filter,
            uniques,
            metadata,
        ))
    } else {
        None
    };

    match (near_vector, text_specs.is_empty()) {
        // Hybrid fusion needs one text query; with multiple predicates the
        // highest-boosted one rides the hybrid path and the rest apply as
        // residual filters downstream.
        (Some(vec), false) => {
            let spec = primary_spec(text_specs);
            let search: Box<dyn ExecOperator> = Box::new(HybridSearchScan {
                type_name: type_name.to_string(),
                field: spec.field.clone(),
                text_query: spec.query.clone(),
                require_all: spec.require_all,
                vector: vec.clone(),
                limit: Some(k),
            });
            if let Some(plan) = scoped_plan.filter(|plan| plan.source.kind() != "full_type_scan") {
                let constraints = build_source_tree(type_name, &plan.source)
                    .unwrap_or_else(|_| Box::new(VecSource::new("empty_constraints", vec![])));
                BaseSource::ScopedSearch {
                    source: Box::new(ScopedTextBM25Scan {
                        type_name: type_name.to_string(),
                        field: spec.field.clone(),
                        op: text_search_op(
                            type_name,
                            &spec.field,
                            &spec.strategy,
                            &spec.query,
                            spec.require_all,
                        )
                        .op,
                        query: spec.query.clone(),
                        limit: None,
                        constraint: constraints,
                    }),
                    plan,
                    shape: "hybrid_search_scoped",
                }
            } else {
                BaseSource::Search(search, hybrid_shape)
            }
        }
        (Some(vec), true) => BaseSource::Search(
            Box::new(VectorKNNScan {
                type_name: type_name.to_string(),
                field: String::new(),
                query: vec.clone(),
                limit: Some(k),
            }),
            "vector_search",
        ),
        (None, false) if text_specs.len() == 1 => {
            let spec = &text_specs[0];
            if let Some(plan) = scoped_plan.filter(|plan| plan.source.kind() != "full_type_scan") {
                let constraints = build_source_tree(type_name, &plan.source)
                    .unwrap_or_else(|_| Box::new(VecSource::new("empty_constraints", vec![])));
                BaseSource::ScopedSearch {
                    source: Box::new(ScopedTextBM25Scan {
                        type_name: type_name.to_string(),
                        field: spec.field.clone(),
                        op: text_search_op(
                            type_name,
                            &spec.field,
                            &spec.strategy,
                            &spec.query,
                            spec.require_all,
                        )
                        .op,
                        query: spec.query.clone(),
                        limit: None,
                        constraint: constraints,
                    }),
                    plan,
                    shape: "text_bm25_scoped",
                }
            } else {
                BaseSource::Search(
                    Box::new(text_search_op(
                        type_name,
                        &spec.field,
                        &spec.strategy,
                        &spec.query,
                        spec.require_all,
                    )),
                    "text_bm25",
                )
            }
        }
        (None, false) => {
            let search: Box<dyn ExecOperator> = Box::new(MultiTextScan {
                type_name: type_name.to_string(),
                specs: text_specs.to_vec(),
                limit: None,
            });
            if let Some(plan) = scoped_plan.filter(|plan| plan.source.kind() != "full_type_scan") {
                let constraints = build_source_tree(type_name, &plan.source)
                    .unwrap_or_else(|_| Box::new(VecSource::new("empty_constraints", vec![])));
                BaseSource::ScopedSearch {
                    source: Box::new(ScopedMultiTextScan {
                        type_name: type_name.to_string(),
                        specs: text_specs.to_vec(),
                        limit: None,
                        constraint: constraints,
                    }),
                    plan,
                    shape: "multi_text_bm25_scoped",
                }
            } else {
                BaseSource::Search(search, "multi_text_bm25")
            }
        }
        (None, true) => BaseSource::Planned(plan_candidates(
            db_name, type_name, filter, uniques, metadata,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_scan_pipeline(
    db_name: &str,
    type_name: &str,
    filter: &RawFilterMap,
    sort: &HashMap<String, Value>,
    first: Option<usize>,
    after: Option<&str>,
    offset: Option<usize>,
    near_vector: Option<&Vec<f64>>,
    text_specs: &[TextQuerySpec],
    uniques: &[String],
    metadata: &HashMap<String, QueryTypeMetadata>,
    runtime: &dyn PlannerRuntime,
    ctx: &mut ExecContext,
) -> BuiltPipeline {
    let keys = lower_sort_map(sort);
    let base = build_base_source(
        db_name,
        type_name,
        filter,
        uniques,
        metadata,
        near_vector,
        text_specs,
        first.unwrap_or(50) * 4,
        "hybrid_search",
    );

    // Row-level residual: full lowered filter for search-driven sources;
    // for planned bases the plan's own (semi-join-stripped) residual.
    let residual: Option<LogicalFilter> = match &base {
        BaseSource::Search(..) | BaseSource::ScopedSearch { .. } => {
            if filter.is_empty() {
                None
            } else {
                Some(lower_filter_map(filter))
            }
        }
        BaseSource::Planned(plan) => plan.residual.clone(),
    };

    let shape: String;
    let mut used_candidates = false;
    let mut planned_full_scan = false;
    let mut kept_plan: Option<CandidatePlan> = None;
    let source: Box<dyn ExecOperator> = match base {
        BaseSource::Search(op, s) => {
            shape = s.to_string();
            op
        }
        BaseSource::Planned(plan) => {
            let narrowed = plan.source.kind() != "full_type_scan";
            used_candidates = narrowed;
            planned_full_scan = !narrowed;
            shape = if narrowed {
                plan.source.kind().to_string()
            } else {
                "full_type_scan_streaming".to_string()
            };
            kept_plan = Some(plan);
            let p = kept_plan.as_ref().expect("planned base captured");
            match build_source_tree(type_name, &p.source) {
                Ok(op) => op,
                Err(_) => Box::new(VecSource::new(
                    "relation_bridge",
                    p.execute_uids(runtime).unwrap_or_default(),
                )),
            }
        }
        BaseSource::ScopedSearch {
            source,
            plan,
            shape: s,
        } => {
            let narrowed = plan.source.kind() != "full_type_scan";
            used_candidates = narrowed;
            shape = s.to_string();
            kept_plan = Some(plan);
            source
        }
    };

    // Ordered-index fast path: legacy attempted sorted_index_scan BEFORE any
    // other execution whenever a sort was requested. A successful probe is
    // authoritative even when it returns zero rows; only a missing index
    // falls through to the general chain.
    //
    // Not for text searches: this source replaces the text scan, and residual
    // filters do not re-check text, so unmatched rows would be returned.
    if text_specs.is_empty()
        && !keys.is_empty()
        && keys[0]
            .path
            .segments
            .iter()
            .all(|s| matches!(s, FieldSegment::Field(_)))
    {
        let field = match keys[0].path.segments.first() {
            Some(FieldSegment::Field(f)) => f.clone(),
            _ => unreachable!("non-Field segments excluded above"),
        };
        let probe = OrderedIndexScan {
            type_name: type_name.to_string(),
            field: field.clone(),
            direction: keys[0].direction.clone(),
            cursor: None,
            limit: None,
        };
        if let FlowResult::Rows(batches) = probe.execute(ctx) {
            let uids = batches
                .into_iter()
                .flat_map(|b| b.0.into_iter().map(|e| e.uid))
                .collect();
            metrics::counter!(
                "vardadb_planner_access_total",
                "shape" => "ordered_index_scan".to_string()
            )
            .increment(1);
            let src = VecSource::ordered(
                format!("ordered_index_probe {}.{}", type_name, field),
                uids,
                field,
                keys[0].direction.clone(),
            );
            return BuiltPipeline {
                root: finish_chain(
                    Box::new(src),
                    Some(lower_filter_map(filter)),
                    &keys,
                    after,
                    offset,
                    first,
                    true,
                ),
                shape: "ordered_index_scan".to_string(),
                used_candidates: true,
                plan: kept_plan.take(),
            };
        }
    }

    // Seek semantics (absent cursor yields nothing) apply exactly when legacy
    // streamed the type prefix range WITHOUT sorting: no narrowing plan and no
    // sort keys. When a sort was requested but the ordered probe failed,
    // legacy's tail applied positional keep-all-if-absent semantics instead.
    let mut root = finish_chain(
        source,
        residual,
        &keys,
        after,
        offset,
        first,
        planned_full_scan && keys.is_empty(),
    );
    if let (Some(page), None, None, [_]) = (first, near_vector, after, text_specs) {
        if keys.is_empty() {
            root = GrowingLimitOperator::boxed(root, page, offset.unwrap_or(0));
        }
    }
    BuiltPipeline {
        root,
        shape,
        used_candidates,
        plan: kept_plan,
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_chain(
    source: Box<dyn ExecOperator>,
    residual: Option<LogicalFilter>,
    keys: &[crate::query_planner::ir::OrderKey],
    after: Option<&str>,
    offset: Option<usize>,
    first: Option<usize>,
    seek_cursor: bool,
) -> Box<dyn ExecOperator> {
    let mut node = source;
    if let Some(f) = residual {
        if !f.is_empty_conjunction() {
            node = FilterOperator::boxed(node, f);
        }
    }
    if !keys.is_empty() {
        node = SortOperator::boxed(node, keys.to_vec());
    }
    let after_uid = after.and_then(|s| s.parse::<u64>().ok());
    node = if seek_cursor {
        CursorSkipOperator::seek_boxed(node, after_uid)
    } else {
        CursorSkipOperator::boxed(node, after_uid)
    };
    if let Some(skip) = offset {
        node = OffsetOperator::boxed(node, skip);
    }
    if let Some(limit) = first {
        node = LimitOperator::boxed(node, limit);
    }
    node
}

/// Relation list pipelines (Stage 2.2a): edge scan -> optional cosine re-rank
/// -> residual filter -> sort -> cursor -> offset -> limit. Mirrors legacy
/// `resolve_list_internal` exactly; its cursor is positional keep-all-if-absent.
#[allow(clippy::too_many_arguments)]
pub fn build_relation_pipeline(
    parent_uid: u64,
    field_name: &str,
    filter: &RawFilterMap,
    sort: &HashMap<String, Value>,
    first: Option<usize>,
    after: Option<&str>,
    offset: Option<usize>,
    near_vector: Option<Vec<f64>>,
) -> BuiltPipeline {
    use crate::query_planner::operators::relation::{CosineRerankOperator, RelatedIdsSource};

    let mut shape = "related_ids".to_string();
    let mut source: Box<dyn ExecOperator> = Box::new(RelatedIdsSource::new(parent_uid, field_name));
    if let Some(vec) = near_vector {
        source = CosineRerankOperator::boxed(source, vec);
        shape = "relation_cosine_rerank".to_string();
    }
    let keys = lower_sort_map(sort);
    let residual = if filter.is_empty() {
        None
    } else {
        Some(lower_filter_map(filter))
    };
    BuiltPipeline {
        root: finish_chain(source, residual, &keys, after, offset, first, false),
        shape,
        used_candidates: false,
        plan: None,
    }
}

/// Count pipelines carry no pagination and never take the ordered fast path.
/// Shape tags mirror legacy `count_nodes_internal`: hybrid counts under
/// `vector_search`, text-only under `text_bm25`.
pub fn build_count_pipeline(
    db_name: &str,
    type_name: &str,
    filter: &RawFilterMap,
    near_vector: Option<&Vec<f64>>,
    text_specs: &[TextQuerySpec],
    uniques: &[String],
    metadata: &HashMap<String, QueryTypeMetadata>,
    runtime: &dyn PlannerRuntime,
) -> BuiltPipeline {
    let base = build_base_source(
        db_name,
        type_name,
        filter,
        uniques,
        metadata,
        near_vector,
        text_specs,
        10_000,
        "vector_search",
    );
    let mut kept_plan: Option<CandidatePlan> = None;
    let (shape, used_candidates) = match &base {
        BaseSource::Search(_, s) => ((*s).to_string(), false),
        BaseSource::ScopedSearch { shape, plan, .. } => {
            (shape.to_string(), plan.source.kind() != "full_type_scan")
        }
        BaseSource::Planned(plan) => {
            let narrowed = plan.source.kind() != "full_type_scan";
            (
                if narrowed {
                    plan.source.kind().to_string()
                } else {
                    "full_type_scan_streaming".to_string()
                },
                narrowed,
            )
        }
    };
    let source: Box<dyn ExecOperator> = match base {
        BaseSource::Search(op, _) => op,
        BaseSource::ScopedSearch { source, .. } => source,
        BaseSource::Planned(plan) => {
            kept_plan = Some(plan);
            let p = kept_plan.as_ref().expect("planned base captured");
            match build_source_tree(type_name, &p.source) {
                Ok(op) => op,
                Err(_) => Box::new(VecSource::new(
                    "relation_bridge",
                    p.execute_uids(runtime).unwrap_or_default(),
                )),
            }
        }
    };
    let residual = match &kept_plan {
        Some(plan) => plan.residual.clone(),
        None => {
            if filter.is_empty() {
                None
            } else {
                Some(lower_filter_map(filter))
            }
        }
    };
    let root = match residual {
        Some(f) if !f.is_empty_conjunction() => FilterOperator::boxed(source, f),
        _ => source,
    };
    BuiltPipeline {
        root,
        shape,
        used_candidates,
        plan: kept_plan,
    }
}
