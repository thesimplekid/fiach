use serde_json::{Value, json};

use super::FixKind;

const BLOCKED_STATUSES: [&str; 3] = ["needs_info", "needs_decision", "needs_review"];

fn non_blank_string() -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "pattern": "\\S"
    })
}

fn empty_string_array() -> Value {
    json!({
        "type": "array",
        "maxItems": 0,
        "items": { "type": "string" }
    })
}

/// JSON Schema enforced by `FinalOutputOperation` for one issue-worker phase.
pub(super) fn schema(verify: bool, kind: FixKind) -> Value {
    let blocked_branch = if verify {
        json!({
            "properties": {
                "status": { "enum": BLOCKED_STATUSES },
                "test_files": empty_string_array(),
                "reproduction": empty_string_array(),
                "approved": { "const": false }
            }
        })
    } else {
        json!({
            "properties": {
                "status": { "enum": BLOCKED_STATUSES },
                "approved": { "const": false }
            }
        })
    };

    let (statuses, branches) = if verify {
        let verified_branch = json!({
            "properties": {
                "status": { "const": "verified" },
                "test_files": empty_string_array(),
                "reproduction": empty_string_array(),
                "approved": { "const": true }
            }
        });
        (
            vec!["verified", "needs_info", "needs_decision", "needs_review"],
            vec![verified_branch, blocked_branch],
        )
    } else if kind == FixKind::Investigation {
        (BLOCKED_STATUSES.to_vec(), vec![blocked_branch])
    } else {
        let test_files = match kind {
            FixKind::Bug => json!({
                "type": "array",
                "minItems": 1,
                "items": non_blank_string()
            }),
            FixKind::Maintenance => empty_string_array(),
            FixKind::TestMaintenance => json!({
                "type": "array",
                "items": non_blank_string()
            }),
            FixKind::Investigation => unreachable!(),
        };
        let candidate_branch = json!({
            "properties": {
                "status": { "const": "candidate" },
                "test_files": test_files,
                "reproduction": {
                    "type": "array",
                    "minItems": 1,
                    "prefixItems": [non_blank_string()],
                    "items": { "type": "string" }
                },
                "approved": { "const": false }
            }
        });
        (
            vec!["candidate", "needs_info", "needs_decision", "needs_review"],
            vec![candidate_branch, blocked_branch],
        )
    };

    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["status", "summary", "test_files", "reproduction", "approved"],
        "properties": {
            "status": { "type": "string", "enum": statuses },
            "summary": non_blank_string(),
            "test_files": { "type": "array", "items": { "type": "string" } },
            "reproduction": { "type": "array", "items": { "type": "string" } },
            "approved": { "type": "boolean" }
        },
        "oneOf": branches
    })
}

#[cfg(test)]
mod tests {
    use oi_kit_agent::final_output::FinalOutputTool;

    use super::*;
    use crate::issues::worker::Report;

    fn report() -> Report {
        Report {
            status: "candidate".into(),
            summary: "Fix with regression coverage".into(),
            test_files: vec!["tests/regression.rs".into()],
            reproduction: vec!["cargo".into(), "test".into()],
            approved: false,
        }
    }

    fn validate(
        report: &Report,
        verify: bool,
        kind: FixKind,
    ) -> Result<String, rmcp::model::ErrorData> {
        let tool = FinalOutputTool::try_new(schema(verify, kind)).unwrap();
        let args = serde_json::to_value(report).unwrap().as_object().cloned();
        tool.validate(args)
    }

    #[test]
    fn validates_phase_status_and_validation_policy() {
        let candidate = report();
        assert!(validate(&candidate, false, FixKind::Bug).is_ok());
        assert!(validate(&candidate, true, FixKind::Bug).is_err());
        assert!(validate(&candidate, false, FixKind::Investigation).is_err());
        assert!(validate(&candidate, false, FixKind::Maintenance).is_err());

        let mut maintenance = candidate.clone();
        maintenance.test_files.clear();
        assert!(validate(&maintenance, false, FixKind::Maintenance).is_ok());
        assert!(validate(&maintenance, false, FixKind::Bug).is_err());
        assert!(validate(&maintenance, false, FixKind::TestMaintenance).is_ok());
        assert!(validate(&candidate, false, FixKind::TestMaintenance).is_ok());

        maintenance.reproduction.clear();
        assert!(validate(&maintenance, false, FixKind::Maintenance).is_err());

        let mut verdict = maintenance;
        verdict.status = "verified".into();
        assert!(validate(&verdict, true, FixKind::Bug).is_err());
        verdict.approved = true;
        assert!(validate(&verdict, true, FixKind::Bug).is_ok());

        verdict.status = "needs_review".into();
        assert!(validate(&verdict, true, FixKind::Bug).is_err());
        verdict.approved = false;
        assert!(validate(&verdict, true, FixKind::Bug).is_ok());
        assert!(validate(&verdict, false, FixKind::Investigation).is_ok());

        verdict.summary = " ".into();
        assert!(validate(&verdict, false, FixKind::Bug).is_err());
    }

    #[test]
    fn rejects_missing_or_unknown_fields() {
        let tool = FinalOutputTool::try_new(schema(false, FixKind::Bug)).unwrap();
        let mut args = serde_json::to_value(report())
            .unwrap()
            .as_object()
            .unwrap()
            .clone();
        args.remove("summary");
        assert!(tool.validate(Some(args.clone())).is_err());

        args.insert("summary".into(), "Fixed and tested".into());
        args.insert("unexpected".into(), true.into());
        assert!(tool.validate(Some(args.clone())).is_err());

        args.remove("unexpected");
        assert!(tool.validate(Some(args)).is_ok());
    }
}
