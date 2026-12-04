//! The query's shape on the root span: which parameters a call sent, never what it sent in them.
//!
//! A list call is otherwise anonymous in a trace — `http.route` says `/api/resources`, and nothing
//! says whether it was a page of a context, an id-set lookup or a tag filter. The raw query string
//! cannot be the answer: it carries search terms, tag values, context refs and resource ids, all of
//! which are the caller's content, and a span attribute is read by the vendor's UI, by MCP clients
//! and by the models behind them.
//!
//! So this records only what is bounded **by construction**:
//!
//! - `query.keys` — the parameter names sent, sorted and deduplicated, **only** from [`QUERY_KEYS`],
//!   the closed vocabulary of names the API documents. A name outside it is never written: a key is
//!   caller-chosen text as much as a value is, and only the vocabulary makes it bounded.
//! - `query.unknown_keys` — how many names fell outside that vocabulary, as a count.
//! - `query.limit` / `query.offset` — recorded only when they parse as integers.
//! - `query.sections` — only names from `ResourceSection::ALL`, sorted; anything else is dropped.
//! - `query.ids_count` — how many ids `ids` named, never the ids.
//!
//! Every other value — `q`, `tags`, `context_ref`, `doc_type_name`, `stage`, `owner`, … — is
//! visible only as its key's presence in `query.keys`.

use std::collections::BTreeSet;

use temper_core::types::resource_view::ResourceSection;
use tracing::Span;

/// Every query-parameter name the API documents, sorted. A name here may appear in
/// `query.keys`; any other name is only counted. Kept a superset of the documented names by
/// `every_documented_query_parameter_is_named`.
pub const QUERY_KEYS: &[&str] = &[
    "actor",
    "after",
    "after_created",
    "after_id",
    "answer",
    "cap",
    "changed_by",
    "cogmap",
    "cogmap_ids",
    "confidence",
    "connection_id",
    "container",
    "container_depth",
    "container_types",
    "context_ref",
    "correlation_id",
    "counts",
    "depth",
    "doc_type_name",
    "email",
    "email_contains",
    "from",
    "goal",
    "group",
    "group_by",
    "has_artifacts",
    "home_id",
    "home_table",
    "idp_key",
    "ids",
    "in",
    "include_folded",
    "include_revoked",
    "intent",
    "invocation_id",
    "k",
    "kb_doc_type_id",
    "kind",
    "kinds",
    "lens",
    "lens_id",
    "limit",
    "model",
    "offset",
    "order",
    "owner",
    "persona",
    "q",
    "rationale",
    "reasoning",
    "retired",
    "sections",
    "seq",
    "sort",
    "stage",
    "standing",
    "status",
    "subject",
    "tags",
    "team",
    "team_id",
    "team_slug",
    "threshold",
];

/// What [`record`] writes, computed apart from the span so it can be asserted on directly.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct QueryShape {
    pub keys: Vec<&'static str>,
    pub unknown_keys: u64,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub sections: Vec<&'static str>,
    pub ids_count: Option<u64>,
}

impl QueryShape {
    /// Read a raw query string. Decoding is `application/x-www-form-urlencoded`, the same as the
    /// handlers' `Query` extractor, so the names counted are the names a handler saw.
    pub fn parse(query: &str) -> Self {
        let Ok(pairs) = serde_urlencoded::from_str::<Vec<(String, String)>>(query) else {
            return Self::default();
        };
        let mut keys = BTreeSet::new();
        let mut shape = Self::default();
        for (key, value) in &pairs {
            let Some(known) = QUERY_KEYS.iter().copied().find(|k| *k == key) else {
                shape.unknown_keys += 1;
                continue;
            };
            keys.insert(known);
            match known {
                "limit" => shape.limit = value.trim().parse().ok(),
                "offset" => shape.offset = value.trim().parse().ok(),
                "ids" => {
                    let count = value.split(',').filter(|id| !id.trim().is_empty()).count();
                    shape.ids_count = Some(count as u64);
                }
                "sections" => {
                    let named: BTreeSet<&'static str> = value
                        .split(',')
                        .filter_map(|piece| {
                            ResourceSection::ALL
                                .iter()
                                .map(|section| section.as_str())
                                .find(|name| *name == piece.trim())
                        })
                        .collect();
                    shape.sections = named.into_iter().collect();
                }
                _ => {}
            }
        }
        shape.keys = keys.into_iter().collect();
        shape
    }
}

/// Record the shape of `query` onto the root span. Absent or empty, nothing is recorded, so a
/// call with no query is told apart from one whose names were all unknown.
pub fn record(span: &Span, query: Option<&str>) {
    let Some(query) = query.filter(|q| !q.is_empty()) else {
        return;
    };
    let shape = QueryShape::parse(query);
    if !shape.keys.is_empty() {
        span.record("query.keys", shape.keys.join(",").as_str());
    }
    if shape.unknown_keys > 0 {
        span.record(
            "query.unknown_keys",
            temper_telemetry::otel_int(shape.unknown_keys),
        );
    }
    if let Some(limit) = shape.limit {
        span.record("query.limit", limit);
    }
    if let Some(offset) = shape.offset {
        span.record("query.offset", offset);
    }
    if !shape.sections.is_empty() {
        span.record("query.sections", shape.sections.join(",").as_str());
    }
    if let Some(count) = shape.ids_count {
        span.record("query.ids_count", temper_telemetry::otel_int(count));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // FAILS IF: a documented query parameter is missing from the vocabulary, so a call that sent
    // it records the name only as an unknown count.
    #[test]
    fn every_documented_query_parameter_is_named() {
        let spec = serde_json::to_value(crate::routes::openapi_spec()).expect("spec serializes");
        let mut missing = BTreeSet::new();
        for item in spec["paths"].as_object().expect("paths").values() {
            for operation in item.as_object().expect("path item").values() {
                let Some(params) = operation.get("parameters").and_then(|p| p.as_array()) else {
                    continue;
                };
                for param in params.iter().filter(|p| p["in"] == "query") {
                    let name = param["name"].as_str().expect("named parameter");
                    if !QUERY_KEYS.contains(&name) {
                        missing.insert(name.to_string());
                    }
                }
            }
        }
        assert!(
            missing.is_empty(),
            "documented query parameters missing from QUERY_KEYS: {missing:?}"
        );
    }

    #[test]
    fn the_vocabulary_is_sorted_and_unique() {
        assert!(QUERY_KEYS.windows(2).all(|w| w[0] < w[1]));
    }

    // FAILS IF: a free-text value — a tag, a search term, a context ref, an id, an unknown key or
    // its value, a section name outside the vocabulary — survives into anything recorded.
    #[test]
    fn values_reach_the_shape_only_when_bounded() {
        let shape = QueryShape::parse(
            "tags=secret-tag&q=secret%20term&context_ref=%40owner%2Fsecret-ctx\
             &ids=019d4add-f49d-7c43-a87d-dda470e5dd9c,,019d4add-f49d-7c43-a87d-dda470e5dd9d\
             &sections=open-meta,secret-section,body&limit=25&offset=nope&secret_key=secret-value",
        );
        assert_eq!(
            shape,
            QueryShape {
                keys: vec![
                    "context_ref",
                    "ids",
                    "limit",
                    "offset",
                    "q",
                    "sections",
                    "tags"
                ],
                unknown_keys: 1,
                limit: Some(25),
                offset: None,
                sections: vec!["body", "open-meta"],
                ids_count: Some(2),
            }
        );
        let rendered = format!("{shape:?}");
        assert!(!rendered.contains("secret"), "{rendered}");
        assert!(!rendered.contains("019d4add"), "{rendered}");
    }

    #[test]
    fn a_limit_that_is_not_an_integer_records_only_its_key() {
        let shape = QueryShape::parse("limit=%ZZ");
        assert_eq!(shape.keys, vec!["limit"]);
        assert_eq!(shape.limit, None);
    }
}
