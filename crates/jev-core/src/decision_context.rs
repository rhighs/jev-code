use serde_json::{Map, Value, json};

use crate::decisions::{State, json_bytes};
use jev_sdk::Criteria;

pub const PENDING: &str = "__jev_pending__";
pub const MAX_DECISION_REQUEST_BYTES: usize = 24_000;
const RADII: [usize; 5] = [40, 20, 10, 4, 2];

pub type Shrink = fn(&Value, usize) -> Option<Value>;

pub struct ContextPart {
    pub key: String,
    pub value: Value,
    pub required: bool,
    pub shrink: Option<Shrink>,
}

#[must_use]
pub fn window_source(value: &Value, level: usize) -> Option<Value> {
    let text = value.as_str()?;
    let radius = *RADII.get(level.checked_sub(1)?)?;
    let lines: Vec<&str> = text
        .strip_suffix('\n')
        .unwrap_or(text)
        .split('\n')
        .collect();
    let at = lines
        .iter()
        .position(|line| line.contains(PENDING))
        .unwrap_or(0);
    let mut head = 0;
    while head < lines.len()
        && head < 6
        && (lines[head].starts_with("import") || lines[head].starts_with("from"))
        && starts_with_word(lines[head])
    {
        head += 1;
    }
    let start = head.max(at.saturating_sub(radius));
    let end = lines.len().min(at + radius + 1);
    let mut out: Vec<String> = lines[..head]
        .iter()
        .map(|line| (*line).to_owned())
        .collect();
    if start > head {
        out.push(format!("# ... {} lines omitted", start - head));
    }
    if start < end {
        out.extend(lines[start..end].iter().map(|line| (*line).to_owned()));
    }
    if end < lines.len() {
        out.push(format!("# ... {} lines omitted", lines.len() - end));
    }
    Some(Value::String(format!("{}\n", out.join("\n"))))
}

fn starts_with_word(line: &str) -> bool {
    let word = if line.starts_with("import") {
        "import"
    } else {
        "from"
    };
    line[word.len()..]
        .chars()
        .next()
        .is_none_or(|next| !(next.is_ascii_alphanumeric() || next == '_'))
}

pub fn build_decision_context(
    parts: &[ContextPart],
    measure: &dyn Fn(&Map<String, Value>) -> usize,
    cap: usize,
) -> (Map<String, Value>, Vec<String>) {
    let mut values: Map<String, Value> = parts
        .iter()
        .map(|part| (part.key.clone(), part.value.clone()))
        .collect();
    let mut trimmed = Vec::new();
    if measure(&values) <= cap {
        return (values, trimmed);
    }
    for part in parts.iter().rev() {
        if part.required {
            continue;
        }
        if let Some(shrink) = part.shrink {
            let mut shrunk = false;
            let mut level = 1;
            while let Some(next) = shrink(&part.value, level) {
                level += 1;
                if values.get(&part.key) == Some(&next) {
                    continue;
                }
                values.insert(part.key.clone(), next);
                shrunk = true;
                if measure(&values) <= cap {
                    break;
                }
            }
            if shrunk {
                trimmed.push(part.key.clone());
            }
        } else {
            values.remove(&part.key);
            trimmed.push(part.key.clone());
        }
        if measure(&values) <= cap {
            break;
        }
    }
    (values, trimmed)
}

#[derive(Clone, Copy, Debug)]
pub struct TaskClip {
    pub prompt: usize,
    pub updates: usize,
    pub keep: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
pub struct HistoryClip {
    pub keep: usize,
    pub output: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct RecordClip {
    pub keep: usize,
    pub args: usize,
    pub output: usize,
    pub data: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
pub struct ConversationClip {
    pub prompt: usize,
    pub summary: usize,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DecisionCompaction {
    pub task: Option<TaskClip>,
    pub history: Option<HistoryClip>,
    pub recent: Option<RecordClip>,
    pub observations: Option<RecordClip>,
    pub conversation: Option<ConversationClip>,
    pub plan: Option<usize>,
}

const BOUNDED: RecordClip = RecordClip {
    keep: 4,
    args: 512,
    output: 800,
    data: Some(512),
};
const CONVERSATION: ConversationClip = ConversationClip {
    prompt: 600,
    summary: 800,
};

pub const DECISION_COMPACTION: DecisionCompaction = DecisionCompaction {
    task: None,
    history: Some(HistoryClip {
        keep: 12,
        output: 200,
    }),
    recent: Some(BOUNDED),
    observations: Some(BOUNDED),
    conversation: Some(CONVERSATION),
    plan: Some(1000),
};

const COMPLETION_RECORDS: RecordClip = RecordClip {
    keep: 8,
    args: 1024,
    output: 2000,
    data: None,
};

pub const COMPLETION_COMPACTION: DecisionCompaction = DecisionCompaction {
    task: None,
    history: Some(HistoryClip {
        keep: 16,
        output: 200,
    }),
    recent: Some(COMPLETION_RECORDS),
    observations: Some(COMPLETION_RECORDS),
    conversation: Some(CONVERSATION),
    plan: Some(1000),
};

pub const ACTION_COMPACTION: DecisionCompaction = DecisionCompaction {
    task: Some(TaskClip {
        prompt: 2000,
        updates: 750,
        keep: Some(4),
    }),
    ..DECISION_COMPACTION
};

pub const ACTION_COMPACTION_LEVELS: [DecisionCompaction; 3] = [
    ACTION_COMPACTION,
    DecisionCompaction {
        task: Some(TaskClip {
            prompt: 800,
            updates: 300,
            keep: Some(2),
        }),
        ..DECISION_COMPACTION
    },
    DecisionCompaction {
        task: Some(TaskClip {
            prompt: 200,
            updates: 120,
            keep: Some(1),
        }),
        ..DECISION_COMPACTION
    },
];

const RETRY_RECORDS: RecordClip = RecordClip {
    keep: 2,
    args: 256,
    output: 400,
    data: Some(256),
};

pub const RETRY_COMPACTION: DecisionCompaction = DecisionCompaction {
    task: None,
    history: Some(HistoryClip {
        keep: 4,
        output: 120,
    }),
    recent: Some(RETRY_RECORDS),
    observations: Some(RETRY_RECORDS),
    conversation: Some(ConversationClip {
        prompt: 200,
        summary: 300,
    }),
    plan: Some(400),
};

#[must_use]
pub fn compact_retry_state(state: &State) -> State {
    compact_decision_state(state, &RETRY_COMPACTION).0
}

#[must_use]
pub fn decision_choice_bytes(state: &State, instructions: &str, criteria: &Criteria) -> usize {
    json_bytes(
        &json!({ "state": state, "questions": { "selection": { "type": "choice", "instructions": instructions, "criteria": criteria } } }),
    )
}

#[must_use]
pub fn decision_probability_bytes(state: &State, instructions: &str) -> usize {
    json_bytes(
        &json!({ "state": state, "questions": { "verdict": { "type": "noul", "instructions": instructions } } }),
    )
}

#[must_use]
pub fn clip_str(text: &str, limit: usize) -> String {
    if text.encode_utf16().count() <= limit {
        return text.to_owned();
    }
    format!("{}\n[context clipped]", utf16_prefix(text, limit))
}

#[must_use]
pub fn utf16_prefix(text: &str, limit: usize) -> &str {
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        units += ch.len_utf16();
        if units > limit {
            return &text[..index];
        }
    }
    text
}

#[must_use]
pub fn clip_text(value: &Value, limit: usize) -> Value {
    match value {
        Value::String(text) => Value::String(clip_str(text, limit)),
        other => other.clone(),
    }
}

fn clip_shape(value: &Value, limit: usize, depth: usize) -> Value {
    match value {
        Value::String(_) => clip_text(value, limit),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| clip_shape(item, limit, depth + 1))
                .collect(),
        ),
        Value::Object(map) if depth < 6 => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), clip_shape(item, limit, depth + 1)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn tail(items: &[Value], keep: usize) -> &[Value] {
    &items[items.len().saturating_sub(keep)..]
}

fn one_line_records(records: &[Value], output: usize) -> Value {
    Value::Array(
        records
            .iter()
            .map(|record| {
                let result = record.get("result");
                let ok = result
                    .and_then(|result| result.get("ok"))
                    .or_else(|| record.get("ok"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let text = result
                    .and_then(|result| result.get("output"))
                    .or_else(|| record.get("output"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let mut line = Map::new();
                for key in ["turn", "tool"] {
                    if let Some(value) = record.get(key) {
                        line.insert(key.to_owned(), value.clone());
                    }
                }
                line.insert("ok".to_owned(), ok);
                line.insert("output".to_owned(), clip_text(&text, output));
                Value::Object(line)
            })
            .collect(),
    )
}

fn bounded_records(records: &[Value], clip: &RecordClip) -> Value {
    Value::Array(
        records
            .iter()
            .map(|record| {
                let mut next = record.as_object().cloned().unwrap_or_default();
                next.insert(
                    "args".to_owned(),
                    clip_shape(
                        record.get("args").unwrap_or(&Value::Object(Map::new())),
                        clip.args,
                        0,
                    ),
                );
                let mut result = record
                    .get("result")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                if let Some(Value::String(output)) = result.get("output") {
                    let clipped = clip_str(output, clip.output);
                    result.insert("output".to_owned(), Value::String(clipped));
                }
                if let (Some(limit), Some(data)) = (clip.data, result.get("data").cloned()) {
                    result.insert("data".to_owned(), clip_shape(&data, limit, 0));
                }
                next.insert("result".to_owned(), Value::Object(result));
                Value::Object(next)
            })
            .collect(),
    )
}

#[must_use]
pub fn compact_decision_state(state: &State, profile: &DecisionCompaction) -> (State, Vec<String>) {
    let mut compacted = state.clone();
    let mut trimmed = Vec::new();
    let mut replace = |key: &str, next: Value| {
        if state.get(key) == Some(&next) {
            return;
        }
        compacted.insert(key.to_owned(), next);
        trimmed.push(key.to_owned());
    };
    if let (Some(clip), Some(Value::Object(task))) = (profile.task, state.get("task")) {
        let mut next = task.clone();
        if let Some(Value::String(prompt)) = task.get("prompt") {
            next.insert(
                "prompt".to_owned(),
                Value::String(clip_str(prompt, clip.prompt)),
            );
        }
        if let Some(Value::Array(updates)) = task.get("updates") {
            let keep = clip.keep.unwrap_or(updates.len());
            next.insert(
                "updates".to_owned(),
                Value::Array(
                    tail(updates, keep)
                        .iter()
                        .map(|update| clip_text(update, clip.updates))
                        .collect(),
                ),
            );
        }
        replace("task", Value::Object(next));
    }
    if let (Some(clip), Some(Value::Array(history))) = (profile.history, state.get("history")) {
        replace(
            "history",
            one_line_records(tail(history, clip.keep), clip.output),
        );
    }
    if let (Some(clip), Some(Value::Array(recent))) = (profile.recent, state.get("recent")) {
        replace("recent", bounded_records(tail(recent, clip.keep), &clip));
    }
    if let (Some(clip), Some(Value::Array(observations))) =
        (profile.observations, state.get("observations"))
    {
        replace(
            "observations",
            bounded_records(tail(observations, clip.keep), &clip),
        );
    }
    if let (Some(clip), Some(Value::Array(conversation))) =
        (profile.conversation, state.get("conversation"))
    {
        let next = conversation
            .iter()
            .map(|entry| {
                let mut value = entry.as_object().cloned().unwrap_or_default();
                let prompt = clip_text(value.get("prompt").unwrap_or(&Value::Null), clip.prompt);
                let summary = clip_text(value.get("summary").unwrap_or(&Value::Null), clip.summary);
                value.insert("prompt".to_owned(), prompt);
                value.insert("summary".to_owned(), summary);
                Value::Object(value)
            })
            .collect();
        replace("conversation", Value::Array(next));
    }
    if let Some(limit) = profile.plan
        && let Some(plan) = state.get("plan")
    {
        replace("plan", clip_text(plan, limit));
    }
    (compacted, trimmed)
}

#[derive(Clone, Debug)]
pub struct DecisionFit {
    pub state: State,
    pub bytes: usize,
    pub cap: usize,
    pub trimmed: Vec<String>,
    pub over_budget: bool,
}

impl DecisionFit {
    #[must_use]
    pub fn trimmed_list(&self) -> String {
        if self.trimmed.is_empty() {
            "none".to_owned()
        } else {
            self.trimmed.join(", ")
        }
    }
}

pub fn fit_decision_state(
    state: &State,
    measure: &dyn Fn(&State) -> usize,
    cap: usize,
    profile: &DecisionCompaction,
) -> DecisionFit {
    let original = measure(state);
    if original <= cap {
        return DecisionFit {
            state: state.clone(),
            bytes: original,
            cap,
            trimmed: Vec::new(),
            over_budget: false,
        };
    }
    let (compacted, trimmed) = compact_decision_state(state, profile);
    let bytes = measure(&compacted);
    DecisionFit {
        state: compacted,
        bytes,
        cap,
        trimmed,
        over_budget: bytes > cap,
    }
}

pub fn fit_decision_state_degrading(
    state: &State,
    measure: &dyn Fn(&State) -> usize,
    cap: usize,
    profiles: &[DecisionCompaction],
) -> DecisionFit {
    let mut last = DecisionFit {
        state: state.clone(),
        bytes: measure(state),
        cap,
        trimmed: Vec::new(),
        over_budget: true,
    };
    for profile in profiles {
        last = fit_decision_state(state, measure, cap, profile);
        if !last.over_budget {
            return last;
        }
    }
    last
}

pub struct AstStateInput<'a> {
    pub objective: &'a str,
    pub context: &'a State,
    pub preview: &'a str,
    pub core: Map<String, Value>,
    pub questions: &'a Value,
    pub cap: usize,
}

#[must_use]
pub fn ast_decision_state(input: &AstStateInput<'_>) -> State {
    let core = input.core.clone();
    let assemble = move |values: &Map<String, Value>| -> State {
        let mut state = State::new();
        state.insert(
            "task".to_owned(),
            values.get("task").cloned().unwrap_or(Value::Null),
        );
        for key in ["recent", "plan"] {
            if let Some(value) = values.get(key) {
                state.insert(key.to_owned(), value.clone());
            }
        }
        let mut generation = core.clone();
        generation.insert(
            "partialSource".to_owned(),
            values.get("source").cloned().unwrap_or(Value::Null),
        );
        if let Some(trimmed) = values.get("trimmed") {
            generation.insert("trimmed".to_owned(), trimmed.clone());
        }
        state.insert("generation".to_owned(), Value::Object(generation));
        state
    };
    let mut parts = vec![
        ContextPart {
            key: "task".into(),
            value: json!({ "prompt": input.objective }),
            required: true,
            shrink: None,
        },
        ContextPart {
            key: "core".into(),
            value: Value::Object(input.core.clone()),
            required: true,
            shrink: None,
        },
        ContextPart {
            key: "source".into(),
            value: Value::String(input.preview.to_owned()),
            required: false,
            shrink: Some(window_source),
        },
        ContextPart {
            key: "recent".into(),
            value: input
                .context
                .get("recent")
                .cloned()
                .unwrap_or_else(|| json!([])),
            required: false,
            shrink: None,
        },
    ];
    if let Some(Value::String(plan)) = input.context.get("plan")
        && !plan.is_empty()
    {
        parts.push(ContextPart {
            key: "plan".into(),
            value: Value::String(plan.clone()),
            required: false,
            shrink: None,
        });
    }
    let questions = input.questions;
    let measure = |values: &Map<String, Value>| {
        json_bytes(&json!({ "state": assemble(values), "questions": questions }))
    };
    let (mut values, trimmed) = build_decision_context(&parts, &measure, input.cap);
    if !trimmed.is_empty() {
        values.insert("trimmed".to_owned(), json!(trimmed));
    }
    assemble(&values)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(value: Value) -> State {
        value.as_object().cloned().unwrap_or_default()
    }

    fn bytes(value: &Value) -> usize {
        json_bytes(value)
    }

    fn source() -> String {
        let mut lines = vec!["import math".to_owned()];
        lines.extend((0..80).map(|index| format!("print({index})")));
        lines.push(format!("print({PENDING})"));
        lines.extend((0..80).map(|index| format!("print({})", index + 100)));
        format!("{}\n", lines.join("\n"))
    }

    fn parts() -> Vec<ContextPart> {
        vec![
            ContextPart {
                key: "task".into(),
                value: json!({ "prompt": "x".repeat(200) }),
                required: true,
                shrink: None,
            },
            ContextPart {
                key: "core".into(),
                value: json!({ "slot": "argument_0", "symbols": ["print"] }),
                required: true,
                shrink: None,
            },
            ContextPart {
                key: "source".into(),
                value: Value::String(source()),
                required: false,
                shrink: Some(window_source),
            },
            ContextPart {
                key: "recent".into(),
                value: json!([{ "tool": "bash", "output": "y".repeat(400) }]),
                required: false,
                shrink: None,
            },
            ContextPart {
                key: "plan".into(),
                value: Value::String("z".repeat(300)),
                required: false,
                shrink: None,
            },
        ]
    }

    fn measure_values(values: &Map<String, Value>) -> usize {
        bytes(&Value::Object(values.clone()))
    }

    fn text(value: &Value) -> &str {
        value.as_str().unwrap_or_default()
    }

    #[test]
    fn parts_that_fit_are_returned_unchanged() {
        let (values, trimmed) = build_decision_context(&parts(), &measure_values, 100_000);
        assert!(trimmed.is_empty());
        assert_eq!(
            values.keys().collect::<Vec<_>>(),
            ["task", "core", "source", "recent", "plan"]
        );
        assert_eq!(values["source"], Value::String(source()));
    }

    #[test]
    fn over_the_cap_optional_parts_drop_newest_first_and_source_windows() {
        let full = measure_values(
            &parts()
                .into_iter()
                .map(|part| (part.key, part.value))
                .collect(),
        );
        let (values, trimmed) = build_decision_context(&parts(), &measure_values, full - 100);
        assert_eq!(trimmed, ["plan"]);
        assert!(!values.contains_key("plan") && values.contains_key("recent"));
        let (values, trimmed) = build_decision_context(&parts(), &measure_values, full - 500);
        assert_eq!(trimmed, ["plan", "recent"]);
        assert_eq!(values["source"], Value::String(source()));
        let (values, trimmed) = build_decision_context(&parts(), &measure_values, 1200);
        assert_eq!(trimmed, ["plan", "recent", "source"]);
        let windowed = text(&values["source"]);
        assert!(windowed.len() < source().len());
        assert!(windowed.contains(PENDING) && windowed.starts_with("import math\n"));
        assert_eq!(values["task"], json!({ "prompt": "x".repeat(200) }));
        assert_eq!(values["core"]["slot"], json!("argument_0"));
        let (values, _) = build_decision_context(&parts(), &measure_values, 10);
        assert!(
            values.contains_key("task")
                && values.contains_key("core")
                && values.contains_key("source")
        );
    }

    #[test]
    fn source_windows_shrink_around_the_pending_marker() {
        let source = Value::String(source());
        let wide = window_source(&source, 1).unwrap_or_default();
        let narrow = window_source(&source, 4).unwrap_or_default();
        assert!(text(&wide).len() > text(&narrow).len());
        assert!(
            text(&narrow).contains(&format!("print({PENDING})"))
                && text(&narrow).starts_with("import math\n")
        );
        assert_eq!(
            window_source(&json!("print(1)\n"), 1),
            Some(json!("print(1)\n"))
        );
        assert_eq!(window_source(&narrow, 99), None);
    }

    fn envelope(candidate: &State) -> usize {
        bytes(&json!({ "state": candidate }))
    }

    #[test]
    fn fitting_states_are_returned_unchanged() {
        let input = state(
            json!({ "task": { "prompt": "small" }, "history": [{ "turn": 1, "tool": "read_file", "ok": true, "output": "ok" }], "recent": [] }),
        );
        let fit = fit_decision_state(
            &input,
            &envelope,
            MAX_DECISION_REQUEST_BYTES,
            &DECISION_COMPACTION,
        );
        assert!(!fit.over_budget);
        assert!(fit.trimmed.is_empty());
        assert_eq!(fit.state, input);
        assert_eq!(fit.bytes, envelope(&input));
        assert_eq!(fit.cap, MAX_DECISION_REQUEST_BYTES);
    }

    #[test]
    fn a_sixty_turn_state_compacts_under_the_cap_and_keeps_newest_evidence() {
        let records: Vec<Value> = (0..60)
            .map(|index| json!({ "turn": index + 1, "tool": "bash", "args": { "command": format!("run {index}"), "timeout_ms": "" }, "result": { "ok": index % 3 != 0, "output": format!("out {index} {}", "x".repeat(5000)) } }))
            .collect();
        let history: Vec<Value> = records[..52].iter().map(|record| json!({ "turn": record["turn"], "tool": record["tool"], "ok": record["result"]["ok"], "output": record["result"]["output"] })).collect();
        let observations: Vec<Value> = (0..8).map(|index| json!({ "turn": index, "tool": "bash", "args": { "command": "observe" }, "result": { "ok": true, "output": "o".repeat(5000) } })).collect();
        let input = state(json!({
            "task": { "prompt": "keep probing" },
            "conversation": [{ "prompt": "c".repeat(3000), "status": "completed", "summary": "s".repeat(3000) }],
            "observations": observations,
            "plan": "p".repeat(4000),
            "history": history,
            "recent": records[52..],
        }));
        let measure = |candidate: &State| bytes(&json!({ "state": candidate, "questions": {} }));
        assert!(measure(&input) > MAX_DECISION_REQUEST_BYTES);
        let fit = fit_decision_state(
            &input,
            &measure,
            MAX_DECISION_REQUEST_BYTES,
            &DECISION_COMPACTION,
        );
        assert!(!fit.over_budget);
        assert!(fit.bytes <= MAX_DECISION_REQUEST_BYTES);
        assert_eq!(
            fit.trimmed,
            ["history", "recent", "observations", "conversation", "plan"]
        );
        let turns = |key: &str| {
            fit.state[key]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .map(|item| item["turn"].clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        assert_eq!(
            turns("recent"),
            [json!(57), json!(58), json!(59), json!(60)]
        );
        assert_eq!(turns("history").len(), 12);
        assert_eq!(turns("history").last(), Some(&json!(52)));
        assert_eq!(
            turns("observations"),
            [json!(4), json!(5), json!(6), json!(7)]
        );
    }

    #[test]
    fn a_required_task_over_the_cap_reports_over_budget() {
        let input =
            state(json!({ "task": { "prompt": "x".repeat(30_000) }, "history": [], "recent": [] }));
        let fit = fit_decision_state(&input, &envelope, 1000, &DECISION_COMPACTION);
        assert!(fit.over_budget);
        assert!(fit.bytes > 1000);
        assert_eq!(text(&fit.state["task"]["prompt"]).len(), 30_000);
    }

    #[test]
    fn a_prior_failure_reason_survives_compaction() {
        let reason = "ERROR: no module named frobnicate";
        let input = state(
            json!({ "task": { "prompt": "run the tool" }, "history": [], "recent": [{ "turn": 4, "tool": "bash", "args": { "command": "frobnicate" }, "result": { "ok": false, "output": format!("{reason}\n{}", "y".repeat(9000)) } }] }),
        );
        let fit = fit_decision_state(&input, &envelope, 1500, &DECISION_COMPACTION);
        assert!(!fit.over_budget);
        let result = &fit.state["recent"][0]["result"];
        assert_eq!(result["ok"], json!(false));
        assert!(text(&result["output"]).contains(reason));
        assert!(text(&result["output"]).contains("[context clipped]"));
    }

    #[test]
    fn the_completion_profile_keeps_result_data() {
        let input = state(
            json!({ "task": { "prompt": "judge" }, "recent": [{ "turn": 1, "tool": "probe", "args": {}, "result": { "ok": true, "output": "done", "data": { "blob": "d".repeat(4000) } } }] }),
        );
        let action = fit_decision_state(&input, &envelope, 1000, &DECISION_COMPACTION);
        assert!(!action.over_budget);
        let completion = fit_decision_state(&input, &envelope, 1000, &COMPLETION_COMPACTION);
        assert!(completion.over_budget);
        assert!(
            Value::Object(completion.state)
                .to_string()
                .contains(&"d".repeat(4000))
        );
    }

    #[test]
    fn byte_helpers_measure_the_question_envelope() {
        let input = state(json!({ "task": { "prompt": "x" } }));
        let criteria: Criteria = [
            ("a".to_owned(), "A.".to_owned()),
            ("b".to_owned(), "B.".to_owned()),
        ]
        .into_iter()
        .collect();
        let choice = decision_choice_bytes(&input, "Choose.", &criteria);
        assert_eq!(
            choice,
            bytes(
                &json!({ "state": input, "questions": { "selection": { "type": "choice", "instructions": "Choose.", "criteria": { "a": "A.", "b": "B." } } } })
            )
        );
        let probability = decision_probability_bytes(&input, "Are you sure?");
        assert_eq!(
            probability,
            bytes(
                &json!({ "state": input, "questions": { "verdict": { "type": "noul", "instructions": "Are you sure?" } } })
            )
        );
        assert!(choice > probability);
    }

    fn action_measure(candidate: &State) -> usize {
        let task = candidate.get("task");
        let prompt = task
            .and_then(|task| task.get("prompt"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut parts = vec![prompt.to_owned()];
        if let Some(Value::Array(updates)) = task.and_then(|task| task.get("updates")) {
            parts.extend(updates.iter().filter_map(Value::as_str).map(str::to_owned));
        }
        let instruction = format!(
            "Choose the next action for this coding task:\n{}\nUse the actual workspace and tool outcomes to decide.",
            parts.join("\nUpdate: ")
        );
        decision_choice_bytes(candidate, &instruction, &Criteria::new())
    }

    #[test]
    fn several_long_updates_fit_the_action_profile() {
        let cases = [(8, 4000, 6), (8, 10_000, 6), (20, 1000, 12)];
        for (count, size, turn) in cases {
            let updates: Vec<String> = (0..count).map(|_| "U".repeat(size)).collect();
            let input = state(
                json!({ "task": { "prompt": "P".repeat(4000), "updates": updates, "turn": turn } }),
            );
            assert!(action_measure(&input) > MAX_DECISION_REQUEST_BYTES);
            let fit = fit_decision_state_degrading(
                &input,
                &action_measure,
                MAX_DECISION_REQUEST_BYTES,
                &ACTION_COMPACTION_LEVELS,
            );
            assert!(
                !fit.over_budget,
                "{count} updates of {size}: {} bytes",
                fit.bytes
            );
            let kept = fit.state["task"]["updates"].as_array().map_or(0, Vec::len);
            assert!(
                kept <= ACTION_COMPACTION
                    .task
                    .and_then(|task| task.keep)
                    .unwrap_or(0)
            );
        }
    }

    #[test]
    fn degrading_profiles_clip_the_task_until_it_fits() {
        let input = state(
            json!({ "task": { "prompt": "P".repeat(4000), "updates": ["U".repeat(2000)], "turn": 3 } }),
        );
        let fit =
            fit_decision_state_degrading(&input, &action_measure, 3000, &ACTION_COMPACTION_LEVELS);
        assert!(!fit.over_budget);
        assert_eq!(
            fit.state["task"]["prompt"],
            json!(format!("{}\n[context clipped]", "P".repeat(800)))
        );
        assert_eq!(
            fit.state["task"]["updates"].as_array().map(Vec::len),
            Some(1)
        );
        assert!(fit.trimmed.contains(&"task".to_owned()));
        assert!(fit_decision_state(&input, &action_measure, 3000, &ACTION_COMPACTION).over_budget);
    }

    #[test]
    fn an_unshrinkable_action_state_reports_over_budget() {
        let input = state(
            json!({ "task": { "prompt": "small task", "updates": [] }, "tools": [{ "description": "D".repeat(30_000) }] }),
        );
        let fit = fit_decision_state_degrading(
            &input,
            &action_measure,
            MAX_DECISION_REQUEST_BYTES,
            &ACTION_COMPACTION_LEVELS,
        );
        assert!(fit.over_budget);
        assert!(fit.bytes > MAX_DECISION_REQUEST_BYTES);
        assert_eq!(fit.state["task"]["prompt"], json!("small task"));
    }
}
