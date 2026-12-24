use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use crate::ast;
use crate::blaze::{parse_blaze_query_payload_ast, Language};
use crate::config::{EndpointType, CONFIG};
use crate::errors::FocusError;
use crate::transformed::Transformed;
use crate::util::base64_decode;
use crate::{BeamResult, BeamTask, Metadata, Transform};

/// A single search event recorded by Focus for site-internal metrics.
///
/// This is written as one JSON object per line to a configurable file. The
/// record deliberately contains exact per-criterion search values as well as
/// the *unobfuscated* result counts. It must therefore be treated as
/// trace-level sensitive data and the file placed on a restricted volume.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct SearchEvent {
    pub timestamp: String,
    pub task_id: String,
    pub from: String,
    pub project: String,
    pub flavour: String,
    pub processing_ms: u64,
    pub cached: bool,
    pub status: SearchStatus,
    /// Safe, user-facing error description. Raw internal errors are not
    /// recorded because they may contain sensitive query or response data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The conditions the query used, in query order. This is a list of
    /// criteria, not the query itself: the AND/OR structure is not kept, so
    /// `A AND B` and `A OR B` give the same list. Lens nests its queries as an
    /// OR of search bars, each an AND of categories whose values are ORed, so
    /// the list is unambiguous only for searches from a single search bar.
    pub criteria: Vec<Criterion>,
    /// The *unobfuscated* result counts, in the shape Lens receives them:
    /// totals per group (e.g. `patient`) and facet counts per stratifier.
    pub result: Option<Transformed>,
}

/// The final status of a search, spelt as Beam spells it.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SearchStatus {
    #[default]
    Succeeded,
    PermFailed,
}

impl fmt::Display for SearchStatus {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            SearchStatus::Succeeded => "succeeded",
            SearchStatus::PermFailed => "perm_failed",
        })
    }
}

impl SearchEvent {
    /// A succeeded, uncached search without counts, with the fields every
    /// event shares. Callers set the rest with struct update syntax.
    pub fn new(
        task: &BeamTask,
        project: &str,
        flavour: &str,
        criteria: Vec<Criterion>,
        processing_ms: u64,
    ) -> Self {
        SearchEvent {
            task_id: task.id.to_string(),
            from: task.from.to_string(),
            project: project.to_string(),
            flavour: flavour.to_string(),
            processing_ms,
            criteria,
            ..Default::default()
        }
    }

    /// A one-line summary for the regular log. Unlike the metrics file, the
    /// regular log may leave the site, e.g. in support requests, so the summary
    /// leaves out the criteria values and the result counts.
    pub fn summary(&self) -> String {
        let mut summary = format!(
            "Search {} from {}: {} in {} ms, criteria: {}",
            self.task_id,
            self.from,
            self.status,
            self.processing_ms,
            self.criteria.len()
        );
        if self.cached {
            summary.push_str(", cached");
        }
        if let Some(error) = &self.error {
            summary.push_str(&format!(", error: {error}"));
        }
        summary
    }
}

/// One criterion the user searched for. `values` holds the exact values from
/// the AST (e.g. `["C61"]`, `["male", "female"]`, or the min/max of a range as
/// strings).
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Criterion {
    pub key: String,
    pub operator: ast::ConditionType,
    pub values: Vec<String>,
}

/// Extracts the criteria from an AST, preserving exact values but not the
/// AND/OR structure; see `SearchEvent::criteria`.
pub fn extract_criteria(ast: &ast::Ast) -> Vec<Criterion> {
    let mut result = Vec::new();
    collect_conditions(&ast.ast, &mut result);
    result
}

fn collect_conditions(operation: &ast::Operation, out: &mut Vec<Criterion>) {
    for child in &operation.children {
        match child {
            ast::Child::Condition(condition) => {
                let values = condition_values(&condition.value);
                out.push(Criterion {
                    key: condition.key.clone(),
                    operator: condition.type_.clone(),
                    values,
                });
            }
            ast::Child::Operation(op) => collect_conditions(op, out),
        }
    }
}

fn condition_values(value: &ast::ConditionValue) -> Vec<String> {
    match value {
        ast::ConditionValue::String(s) => vec![s.clone()],
        ast::ConditionValue::StringArray(arr) => arr.clone(),
        ast::ConditionValue::Boolean(b) => vec![b.to_string()],
        ast::ConditionValue::Number(n) => vec![n.to_string()],
        ast::ConditionValue::NumRange(r) => {
            let mut v = Vec::new();
            if let Some(min) = r.min {
                v.push(min.to_string());
            }
            if let Some(max) = r.max {
                v.push(max.to_string());
            }
            v
        }
        ast::ConditionValue::DateRange(r) => {
            let mut v = Vec::new();
            if let Some(min) = &r.min {
                v.push(min.clone());
            }
            if let Some(max) = &r.max {
                v.push(max.clone());
            }
            v
        }
    }
}

/// Logs a one-line summary of a search, and appends the full search event to
/// the configured metrics file, if any.
pub fn record(event: SearchEvent) {
    info!("{}", event.summary());
    if let Some(path) = &CONFIG.metrics_file {
        append_event(event, path);
    }
}

/// Records a task that failed, if it was a monitored search. Successful
/// searches are recorded where they are answered, in `run_cql_query`.
pub fn record_failure(
    task: &BeamTask,
    result: &Result<BeamResult, FocusError>,
    processing_time: Duration,
) {
    let error = match result {
        Ok(res) if matches!(res.status, beam_lib::WorkStatus::PermFailed) => {
            "Failed to execute query."
        }
        Ok(_) => return,
        Err(e) => e.user_facing_error(),
    };
    record_failed_search(task, processing_time.as_millis() as u64, error);
}

/// Whether a failed task took a route whose successful searches are recorded,
/// i.e. the CQL/AST route to Blaze in `process_task`. Failures on other routes
/// (health checks, exporter, LensQL, SQL) must not be recorded either, or
/// failure rates would be inflated. `query` is the task body parsed as a
/// CQL/AST query, if it parses.
fn is_monitored_failure(
    endpoint_type: EndpointType,
    metadata: &Metadata,
    query: Option<&Language>,
) -> bool {
    if matches!(
        metadata.project.as_str(),
        "focus-healthcheck" | "focus-metrics" | "exporter"
    ) || metadata.lensql_version.is_some()
    {
        return false;
    }
    match endpoint_type {
        // Every remaining task takes the CQL/AST route, even unparsable ones.
        EndpointType::Blaze => true,
        // Bodies that are not a CQL/AST query take the SQL route.
        EndpointType::BlazeAndSql => query.is_some(),
        _ => false,
    }
}

/// Records a failed monitored search without exposing the internal error.
///
/// The failure is only known once the task is done, so this reconstructs as
/// much context as it can from the original task. Parts that cannot be read
/// are left out on purpose: on Blaze sites, invalid payloads are still
/// recorded, just without criteria.
fn record_failed_search(task: &BeamTask, processing_ms: u64, error: &str) {
    let metadata: Metadata = serde_json::from_value(task.metadata.clone()).unwrap_or(Metadata {
        project: "default_obfuscation".to_string(),
        task_type: None,
        transform: Transform::None,
        lensql_version: None,
    });
    let query = base64_decode(&task.body)
        .ok()
        .and_then(|data| serde_json::from_slice::<Language>(&data).ok());

    if !is_monitored_failure(CONFIG.endpoint_type, &metadata, query.as_ref()) {
        return;
    }

    let flavour = match CONFIG.endpoint_type {
        EndpointType::Blaze => CONFIG
            .cql_flavour
            .map(|flavour| flavour.name().to_string())
            .unwrap_or_else(|| metadata.project.clone()),
        EndpointType::BlazeAndSql => metadata
            .project
            .parse::<crate::flavours::Flavour>()
            .map(|flavour| flavour.name().to_string())
            .unwrap_or_else(|_| metadata.project.clone()),
        _ => metadata.project.clone(),
    };

    let criteria = query
        .and_then(|query| match query {
            Language::Ast(ast_query) => parse_blaze_query_payload_ast(&ast_query.payload).ok(),
            Language::Cql(_) => None,
        })
        .map(|ast| extract_criteria(&ast))
        .unwrap_or_default();

    record(SearchEvent {
        status: SearchStatus::PermFailed,
        error: Some(error.to_string()),
        ..SearchEvent::new(task, &metadata.project, &flavour, criteria, processing_ms)
    });
}

/// Appends a `SearchEvent` as a single JSON line to the metrics file.
pub fn append_event(mut event: SearchEvent, path: &PathBuf) {
    event.timestamp = format_now();
    let json = match serde_json::to_string(&event) {
        Ok(j) => j,
        Err(e) => {
            warn!("Search metrics: cannot serialize event: {e}");
            return;
        }
    };
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    // The file holds exact criteria and unobfuscated counts, so only its owner
    // may read it. This applies when the file is created.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = match options.open(path) {
        Ok(f) => f,
        Err(e) => {
            error!(
                "Search metrics: cannot open metrics file {}: {e}",
                path.display()
            );
            return;
        }
    };
    if let Err(e) = writeln!(file, "{json}") {
        error!(
            "Search metrics: cannot write to metrics file {}: {e}",
            path.display()
        );
    }
}

fn format_now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod test {
    use super::*;
    use std::collections::BTreeMap;

    use crate::ast::{
        Ast, Child, Condition, ConditionType, ConditionValue, NumRange, Operand, Operation,
    };

    fn ast_with(children: Vec<Child>) -> Ast {
        Ast {
            ast: Operation {
                operand: Operand::And,
                children,
            },
            id: "a6f1ccf3-ebf1-424f-9d69-4e5d135f2340".into(),
        }
    }

    fn cond(key: &str, operator: ConditionType, value: ConditionValue) -> Child {
        Child::Condition(Condition {
            key: key.to_string(),
            type_: operator,
            value,
        })
    }

    #[test]
    fn test_extract_criteria_exact_values() {
        let ast = ast_with(vec![
            cond(
                "gender",
                ConditionType::Equals,
                ConditionValue::String("male".into()),
            ),
            cond(
                "sample_kind",
                ConditionType::In,
                ConditionValue::StringArray(vec!["blood-plasma".into(), "tissue-ffpe".into()]),
            ),
            cond(
                "donor_age",
                ConditionType::Between,
                ConditionValue::NumRange(NumRange {
                    min: Some(30.0),
                    max: Some(70.0),
                }),
            ),
        ]);
        let criteria = extract_criteria(&ast);
        assert_eq!(criteria.len(), 3);
        assert_eq!(criteria[0].key, "gender");
        assert_eq!(criteria[0].values, vec!["male"]);
        assert_eq!(criteria[1].key, "sample_kind");
        assert_eq!(criteria[1].values, vec!["blood-plasma", "tissue-ffpe"]);
        assert_eq!(criteria[2].values, vec!["30", "70"]);
        assert!(matches!(criteria[2].operator, ConditionType::Between));
    }

    #[test]
    fn test_summary_leaves_out_criteria_values_and_counts() {
        let mut totals = BTreeMap::new();
        totals.insert("patient".to_string(), 4321);
        let event = SearchEvent {
            task_id: "task-1".into(),
            from: "spot.proxy1.broker".into(),
            status: SearchStatus::Succeeded,
            processing_ms: 7,
            cached: true,
            criteria: vec![
                Criterion {
                    key: "diagnosis".into(),
                    operator: ConditionType::Equals,
                    values: vec!["C61".into()],
                },
                Criterion {
                    key: "gender".into(),
                    operator: ConditionType::Equals,
                    values: vec!["male".into()],
                },
            ],
            result: Some(Transformed {
                totals,
                stratifiers: BTreeMap::new(),
            }),
            ..Default::default()
        };

        let summary = event.summary();
        assert_eq!(
            summary,
            "Search task-1 from spot.proxy1.broker: succeeded in 7 ms, criteria: 2, cached"
        );
        for sensitive in ["C61", "male", "diagnosis", "4321"] {
            assert!(!summary.contains(sensitive), "{sensitive} in {summary}");
        }
    }

    #[test]
    fn test_summary_of_failure_has_safe_error() {
        let event = SearchEvent {
            task_id: "task-2".into(),
            from: "spot.proxy1.broker".into(),
            status: SearchStatus::PermFailed,
            processing_ms: 3,
            error: Some("Cannot parse query.".into()),
            ..Default::default()
        };
        assert_eq!(
            event.summary(),
            "Search task-2 from spot.proxy1.broker: perm_failed in 3 ms, criteria: 0, error: Cannot parse query."
        );
    }

    #[test]
    fn test_append_event_writes_one_json_line_per_event() {
        let path = std::env::temp_dir().join(format!(
            "focus-metrics-test-{}-{}.jsonl",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));

        let mut totals = BTreeMap::new();
        totals.insert("patient".to_string(), 120);
        append_event(
            SearchEvent {
                task_id: "task-1".into(),
                from: "spot.proxy1.broker".into(),
                project: "bbmri".into(),
                status: SearchStatus::Succeeded,
                criteria: vec![Criterion {
                    key: "gender".into(),
                    operator: ConditionType::Equals,
                    values: vec!["male".into()],
                }],
                result: Some(Transformed {
                    totals,
                    stratifiers: BTreeMap::new(),
                }),
                ..Default::default()
            },
            &path,
        );
        append_event(
            SearchEvent {
                task_id: "task-2".into(),
                status: SearchStatus::PermFailed,
                error: Some("Cannot parse query.".into()),
                ..Default::default()
            },
            &path,
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "metrics file must be owner-only");
        }

        let contents = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();

        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 2);
        // Only failures carry an error message.
        assert!(!lines[0].contains("\"error\""));
        let first: SearchEvent = serde_json::from_str(lines[0]).unwrap();
        let second: SearchEvent = serde_json::from_str(lines[1]).unwrap();

        assert_eq!(first.task_id, "task-1");
        assert_eq!(first.criteria[0].key, "gender");
        assert_eq!(first.criteria[0].values, vec!["male"]);
        assert_eq!(first.result.unwrap().totals["patient"], 120);
        // append_event stamps the event with the current time.
        assert!(chrono::DateTime::parse_from_rfc3339(&first.timestamp).is_ok());

        assert_eq!(second.task_id, "task-2");
        assert_eq!(second.status, SearchStatus::PermFailed);
        assert_eq!(second.error.as_deref(), Some("Cannot parse query."));
        assert!(second.result.is_none());
    }

    fn metadata(json: &str) -> Metadata {
        serde_json::from_str(json).unwrap()
    }

    fn ast_query() -> Language {
        serde_json::from_str(r#"{"lang": "ast", "payload": ""}"#).unwrap()
    }

    #[test]
    fn test_failure_on_blaze_search_route_is_monitored() {
        let bbmri = metadata(r#"{"project": "bbmri"}"#);
        assert!(is_monitored_failure(
            EndpointType::Blaze,
            &bbmri,
            Some(&ast_query())
        ));
        // Unparsable bodies on a Blaze site still took the search route.
        assert!(is_monitored_failure(EndpointType::Blaze, &bbmri, None));
        assert!(is_monitored_failure(
            EndpointType::BlazeAndSql,
            &bbmri,
            Some(&ast_query())
        ));
    }

    #[test]
    fn test_failure_off_search_route_is_not_monitored() {
        let bbmri = metadata(r#"{"project": "bbmri"}"#);
        // SQL tasks on a Blaze-and-SQL site
        assert!(!is_monitored_failure(
            EndpointType::BlazeAndSql,
            &bbmri,
            None
        ));
        // LensQL tasks
        let lensql = metadata(r#"{"project": "bbmri", "lensql_version": 1}"#);
        assert!(!is_monitored_failure(
            EndpointType::Blaze,
            &lensql,
            Some(&ast_query())
        ));
        // Internal projects
        for project in ["focus-healthcheck", "focus-metrics", "exporter"] {
            let internal = metadata(&format!(r#"{{"project": "{project}"}}"#));
            assert!(!is_monitored_failure(EndpointType::Blaze, &internal, None));
        }
        // Sites without Blaze
        assert!(!is_monitored_failure(
            EndpointType::Omop,
            &bbmri,
            Some(&ast_query())
        ));
    }
}
