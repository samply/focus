use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use tracing::{error, warn};

use crate::ast;
use crate::mr::MeasureReport;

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
    /// Final Beam-compatible status of the task (for example `succeeded` or
    /// `perm_failed`).
    pub status: String,
    pub outcome: String,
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
    pub result: Option<ResultCounts>,
}

impl SearchEvent {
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
    pub operator: String,
    pub values: Vec<String>,
}

/// Unobfuscated result counts extracted from the MeasureReport.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct ResultCounts {
    /// Total counts per group, keyed by group code text (e.g. "patient").
    pub totals: BTreeMap<String, u64>,
    /// Facet distributions per group, keyed by `"<group>|<facet code>"`.
    pub facets: BTreeMap<String, BTreeMap<String, u64>>,
}

/// A per-record outcome tag, serialized into `SearchEvent.outcome`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Success,
    Failed,
}

impl Outcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Success => "success",
            Outcome::Failed => "failed",
        }
    }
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
                    operator: format!("{:?}", condition.type_),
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

/// Extracts the unobfuscated counts from a MeasureReport.
pub fn extract_result_counts(measure_report: &MeasureReport) -> ResultCounts {
    let mut counts = ResultCounts::default();
    for group in &measure_report.group {
        let group_code = group.code.text.clone();
        if let Some(first) = group.population.first() {
            counts.totals.insert(group_code.clone(), first.count);
        }
        for stratifier in &group.stratifier {
            let facet_code = stratifier
                .code
                .first()
                .map(|c| c.text.clone())
                .unwrap_or_default();
            let key = format!("{}|{}", group_code, facet_code);
            let mut values = BTreeMap::new();
            if let Some(strata) = &stratifier.stratum {
                for stratum in strata {
                    if let Some(pop) = stratum.population.first() {
                        values.insert(stratum.value.text.clone(), pop.count);
                    }
                }
            }
            if !values.is_empty() {
                counts.facets.insert(key, values);
            }
        }
    }
    counts
}

/// Appends a `SearchEvent` as a single JSON line to the metrics file.
pub fn append_event(mut event: SearchEvent, path: &PathBuf) {
    event.timestamp = format_now();
    let json = match serde_json::to_string(&event) {
        Ok(j) => j,
        Err(e) => {
            warn!("Series metrics: cannot serialize event: {e}");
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
                "Series metrics: cannot open metrics file {}: {e}",
                path.display()
            );
            return;
        }
    };
    if let Err(e) = writeln!(file, "{json}") {
        error!(
            "Series metrics: cannot write to metrics file {}: {e}",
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
        assert_eq!(criteria[2].operator, "Between");
    }

    #[test]
    fn test_extract_result_counts_from_fixture() {
        let raw = include_str!("../resources/test/measure_report_bbmri.json");
        let mr: MeasureReport = serde_json::from_str(raw).unwrap();
        let counts = extract_result_counts(&mr);
        assert!(!counts.totals.is_empty());
        // Prism used "patient" for catalogue, Lens uses "patients"
        assert!(counts.totals.contains_key("patients"));
    }

    #[test]
    fn test_failure_event_serializes_status_and_safe_error() {
        let event = SearchEvent {
            status: "perm_failed".into(),
            outcome: Outcome::Failed.as_str().into(),
            error: Some("Cannot parse query.".into()),
            ..Default::default()
        };

        let json = serde_json::to_value(event).unwrap();
        assert_eq!(json["status"], "perm_failed");
        assert_eq!(json["outcome"], "failed");
        assert_eq!(json["error"], "Cannot parse query.");
        assert!(json["result"].is_null());
    }

    #[test]
    fn test_success_event_omits_error() {
        let event = SearchEvent {
            status: "succeeded".into(),
            outcome: Outcome::Success.as_str().into(),
            ..Default::default()
        };

        let json = serde_json::to_value(event).unwrap();
        assert!(json.get("error").is_none());
    }

    #[test]
    fn test_summary_leaves_out_criteria_values_and_counts() {
        let mut totals = BTreeMap::new();
        totals.insert("patient".to_string(), 4321);
        let event = SearchEvent {
            task_id: "task-1".into(),
            from: "spot.proxy1.broker".into(),
            status: "succeeded".into(),
            processing_ms: 7,
            cached: true,
            criteria: vec![
                Criterion {
                    key: "diagnosis".into(),
                    operator: "Equals".into(),
                    values: vec!["C61".into()],
                },
                Criterion {
                    key: "gender".into(),
                    operator: "Equals".into(),
                    values: vec!["male".into()],
                },
            ],
            result: Some(ResultCounts {
                totals,
                facets: BTreeMap::new(),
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
            status: "perm_failed".into(),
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
                status: "succeeded".into(),
                outcome: Outcome::Success.as_str().into(),
                criteria: vec![Criterion {
                    key: "gender".into(),
                    operator: "Equals".into(),
                    values: vec!["male".into()],
                }],
                result: Some(ResultCounts {
                    totals,
                    facets: BTreeMap::new(),
                }),
                ..Default::default()
            },
            &path,
        );
        append_event(
            SearchEvent {
                task_id: "task-2".into(),
                status: "perm_failed".into(),
                outcome: Outcome::Failed.as_str().into(),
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
        let first: SearchEvent = serde_json::from_str(lines[0]).unwrap();
        let second: SearchEvent = serde_json::from_str(lines[1]).unwrap();

        assert_eq!(first.task_id, "task-1");
        assert_eq!(first.criteria[0].key, "gender");
        assert_eq!(first.criteria[0].values, vec!["male"]);
        assert_eq!(first.result.unwrap().totals["patient"], 120);
        // append_event stamps the event with the current time.
        assert!(chrono::DateTime::parse_from_rfc3339(&first.timestamp).is_ok());

        assert_eq!(second.task_id, "task-2");
        assert_eq!(second.status, "perm_failed");
        assert_eq!(second.error.as_deref(), Some("Cannot parse query."));
        assert!(second.result.is_none());
    }
}
