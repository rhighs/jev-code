use indexmap::IndexSet;
use serde::Serialize;
use serde_json::Value;

use crate::types::{RunStatus, ToolRecord};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RunSummary {
    pub status: RunStatus,
    pub reason: String,
    pub facts: Vec<String>,
    pub omitted: usize,
}

fn text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(value) => value.to_string(),
        None => "undefined".to_owned(),
    }
}

#[must_use]
pub fn summary_facts(records: &[ToolRecord]) -> Vec<String> {
    let mut facts = IndexSet::new();
    for record in records.iter().filter(|record| record.result.ok) {
        let data = record.result.data.as_ref();
        match record.tool.as_str() {
            "write_file" => facts.insert(format!("Wrote {}.", text(record.args.get("path")))),
            "write_files" => {
                for path in data
                    .and_then(|data| data.get("paths"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    facts.insert(format!("Wrote {}.", text(Some(path))));
                }
                false
            }
            "edit_file" => facts.insert(format!("Edited {}.", text(record.args.get("path")))),
            "read_file" => facts.insert(format!("Read {}.", text(record.args.get("path")))),
            "list_files" => facts.insert(format!("Listed {}.", text(record.args.get("path")))),
            "set_plan" => false,
            "bash" => {
                let code = data
                    .and_then(|data| data.get("exitCode"))
                    .filter(|code| !code.is_null());
                facts.insert(format!(
                    "Bash exited with code {}.",
                    code.map_or_else(|| "unknown".to_owned(), |code| text(Some(code)))
                ))
            }
            tool => facts.insert(format!(
                "Ran {tool}: {}",
                record.result.output.chars().take(200).collect::<String>()
            )),
        };
    }
    facts.into_iter().collect()
}

#[must_use]
pub fn completion_summary(records: &[ToolRecord]) -> String {
    let values = summary_facts(records);
    if values.is_empty() {
        return "Jev reported completion; no external tool actions were performed.".to_owned();
    }
    let mut summary = values[..values.len().min(12)].join("\n");
    if values.len() > 12 {
        summary.push_str(&format!(
            "\n{} additional outcomes are in the run log.",
            values.len() - 12
        ));
    }
    summary
}

#[must_use]
pub fn run_summary(status: RunStatus, summary: &str, records: &[ToolRecord]) -> RunSummary {
    let facts = summary_facts(records);
    let stated = completion_summary(records);
    let reason = summary
        .strip_prefix(stated.as_str())
        .map_or_else(|| summary.to_owned(), |rest| rest.trim().to_owned());
    let omitted = facts.len().saturating_sub(12);
    RunSummary {
        status,
        reason,
        facts: facts.into_iter().take(12).collect(),
        omitted,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn record(tool: &str, args: Value, ok: bool, data: Value) -> Option<ToolRecord> {
        serde_json::from_value(json!({ "turn": 1, "tool": tool, "args": args, "result": { "ok": ok, "output": "out", "data": data } })).ok()
    }

    #[test]
    fn facts_come_from_successful_tool_results_only() {
        let records: Vec<ToolRecord> = [
            record("write_file", json!({ "path": "a.py" }), true, json!(null)),
            record("write_file", json!({ "path": "a.py" }), true, json!(null)),
            record(
                "bash",
                json!({ "command": "x" }),
                true,
                json!({ "exitCode": 0 }),
            ),
            record("read_file", json!({ "path": "b" }), false, json!(null)),
            record("set_plan", json!({}), true, json!(null)),
        ]
        .into_iter()
        .flatten()
        .collect();
        assert_eq!(records.len(), 5);
        assert_eq!(
            summary_facts(&records),
            ["Wrote a.py.", "Bash exited with code 0."]
        );
        assert_eq!(
            completion_summary(&records),
            "Wrote a.py.\nBash exited with code 0."
        );
        assert_eq!(
            completion_summary(&[]),
            "Jev reported completion; no external tool actions were performed."
        );
        let summary = run_summary(
            RunStatus::Completed,
            "Wrote a.py.\nBash exited with code 0.\nAll good.",
            &records,
        );
        assert_eq!(summary.reason, "All good.");
        assert_eq!(summary.omitted, 0);
    }
}
