use std::path::PathBuf;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use serde::ser::{SerializeMap, SerializeStruct};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

pub use jev_sdk::{Error, JsonObject, Result};

pub fn js_number<S: Serializer>(
    value: &f64,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    num(*value).serialize(serializer)
}

pub fn js_number_opt<S: Serializer>(
    value: &Option<f64>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    value.map(num).serialize(serializer)
}

#[must_use]
pub fn num(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9.007_199_254_740_992e15 {
        let text = format!("{value:.0}");
        if let Ok(integer) = text.parse::<i64>() {
            return Value::from(integer);
        }
    }
    serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum FieldKind {
    String {
        #[serde(rename = "allowEmpty", skip_serializing_if = "Option::is_none")]
        allow_empty: Option<bool>,
        #[serde(rename = "maxBytes", skip_serializing_if = "Option::is_none")]
        max_bytes: Option<usize>,
    },
    Number {
        #[serde(skip_serializing_if = "Option::is_none")]
        min: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        default: Option<f64>,
    },
    Boolean,
    Enum {
        choices: IndexMap<String, String>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Field {
    pub description: String,
    #[serde(flatten)]
    pub kind: FieldKind,
}

impl Field {
    #[must_use]
    pub fn string(description: &str) -> Self {
        Self {
            description: description.to_owned(),
            kind: FieldKind::String {
                allow_empty: None,
                max_bytes: None,
            },
        }
    }
}

pub type Fields = IndexMap<String, Field>;
pub type ToolArgs = JsonObject;

pub type PathResolver = Arc<dyn Fn(&str) -> Result<PathBuf> + Send + Sync>;
pub type OutputHook = Arc<dyn Fn(Stream, String) -> BoxFuture<'static, Result<()>> + Send + Sync>;
pub type RequestCheck = Arc<dyn Fn(u64) -> Result<()> + Send + Sync>;
pub type ToolHandler = Arc<
    dyn for<'a> Fn(&'a ToolArgs, &'a ToolContext) -> BoxFuture<'a, Result<ToolResult>>
        + Send
        + Sync,
>;

pub struct ToolContext {
    pub workspace: PathBuf,
    pub signal: jev_sdk::Signal,
    pub resolve_path: PathResolver,
    pub on_output: Option<OutputHook>,
    pub assert_requests: Option<RequestCheck>,
    pub run_context: crate::run_context::RunContext,
}

impl ToolContext {
    #[must_use]
    pub fn new(workspace: PathBuf, signal: jev_sdk::Signal, resolve_path: PathResolver) -> Self {
        Self {
            workspace,
            signal,
            resolve_path,
            on_output: None,
            assert_requests: None,
            run_context: crate::run_context::RunContext::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolEffect {
    Read,
    Write,
    Shell,
}

#[derive(Clone)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub fields: Fields,
    pub effect: ToolEffect,
    pub handler: ToolHandler,
}

impl Tool {
    pub async fn execute(&self, args: &ToolArgs, context: &ToolContext) -> Result<ToolResult> {
        (self.handler)(args, context).await
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub ok: bool,
    pub output: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<JsonObject>,
}

impl ToolResult {
    #[must_use]
    pub fn ok(output: impl Into<String>) -> Self {
        Self {
            ok: true,
            output: output.into(),
            data: None,
        }
    }

    #[must_use]
    pub fn fail(output: impl Into<String>) -> Self {
        Self {
            ok: false,
            output: output.into(),
            data: None,
        }
    }

    #[must_use]
    pub fn with_data(mut self, data: JsonObject) -> Self {
        self.data = Some(data);
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepairKind {
    UnitReplay,
    CandidateReuse,
    ModuleSubstitution,
    UnitRegeneration,
    ModuleRegeneration,
    None,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolRepairRecord {
    pub kind: RepairKind,
    pub target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forced: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolRecord {
    pub turn: u64,
    pub tool: String,
    pub args: ToolArgs,
    pub result: ToolResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repair: Option<ToolRepairRecord>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    Completed,
    Blocked,
    Limited,
    Cancelled,
    Error,
}

impl RunStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Blocked => "blocked",
            Self::Limited => "limited",
            Self::Cancelled => "cancelled",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnTiming {
    pub turn: u64,
    pub duration_ms: u64,
    pub elapsed_ms: u64,
    pub requests: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunResult {
    pub id: String,
    pub started_at: String,
    pub ended_at: String,
    pub duration_ms: u64,
    pub turn_timings: Vec<TurnTiming>,
    pub status: RunStatus,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_summary: Option<String>,
    pub turns: u64,
    pub requests: u64,
    pub usage: Usage,
    pub records: Vec<ToolRecord>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DecisionOption {
    pub label: String,
    #[serde(serialize_with = "js_number")]
    pub probability: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionEventData {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_number_opt"
    )]
    pub confidence: Option<f64>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_number_opt"
    )]
    pub probability: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub questions: Option<u64>,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<DecisionOption>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
    #[serde(flatten)]
    pub identity: DecisionIdentity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub near_tie: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wave: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionIdentity {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate: Option<u64>,
}

impl DecisionIdentity {
    #[must_use]
    pub fn merge(&self, other: &Self) -> Self {
        Self {
            field: other.field.clone().or_else(|| self.field.clone()),
            phase: other.phase.clone().or_else(|| self.phase.clone()),
            slot: other.slot.clone().or_else(|| self.slot.clone()),
            unit: other.unit.clone().or_else(|| self.unit.clone()),
            candidate: other.candidate.or(self.candidate),
        }
    }

    #[must_use]
    pub fn slot(slot: impl Into<String>) -> Self {
        Self {
            slot: Some(slot.into()),
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GridCursor {
    pub row: u64,
    pub column: u64,
    pub offset: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GridProgress {
    pub rows: u64,
    pub columns: u64,
    pub round: u64,
    pub completed: u64,
    pub total: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Decoder {
    Grid,
    Ast,
    Choice,
    Search,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AstProgress {
    pub production: String,
    pub slot: String,
    pub symbols: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextProgress {
    pub decoder: Decoder,
    pub step: u64,
    pub cursor: GridCursor,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grid: Option<GridProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ast: Option<AstProgress>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScoredCell {
    pub index: u64,
    pub row: u64,
    pub column: u64,
    #[serde(serialize_with = "js_number")]
    pub score: f64,
    pub value: String,
    #[serde(serialize_with = "js_probabilities")]
    pub probabilities: IndexMap<String, f64>,
}

fn js_probabilities<S: Serializer>(
    probabilities: &IndexMap<String, f64>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(Some(probabilities.len()))?;
    for (label, probability) in probabilities {
        map.serialize_entry(label, &num(*probability))?;
    }
    map.end()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GridChange {
    #[serde(flatten)]
    pub progress: GridProgress,
    pub cells: Vec<ScoredCell>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TextChange {
    Replace { replace: String },
    Grid { grid: GridChange },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextEventData {
    pub field: String,
    pub bytes: u64,
    pub done: bool,
    pub change: Option<TextChange>,
    #[serde(flatten, serialize_with = "event_progress")]
    pub progress: TextProgress,
}

fn event_progress<S: Serializer>(
    progress: &TextProgress,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    TextProgress {
        bytes: None,
        ..progress.clone()
    }
    .serialize(serializer)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    pub turns: u64,
    pub requests: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResumeInfo {
    pub from: String,
    pub turns: u64,
    pub requests: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StartData {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub schema: u64,
    pub prompt: String,
    pub workspace: String,
    pub decoder: String,
    pub limits: Limits,
    pub journal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume: Option<ResumeInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnData {
    pub files: u64,
    pub plan: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnEndData {
    pub duration_ms: u64,
    pub elapsed_ms: u64,
    pub requests: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionData {
    pub tool: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolStartData {
    pub tool: String,
    pub args: ToolArgs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stream {
    Stdout,
    Stderr,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolOutputData {
    pub stream: Stream,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InputData {
    pub instruction: String,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JournalTimestamp {
    Text(String),
    Millis(u64),
}

impl From<String> for JournalTimestamp {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EndData {
    pub status: RunStatus,
    pub summary: String,
    pub model_summary: Option<String>,
    pub turns: u64,
    pub requests: u64,
    pub usage: Usage,
    pub started_at: JournalTimestamp,
    pub ended_at: JournalTimestamp,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum EventBody {
    Start(StartData),
    Turn(TurnData),
    TurnEnd(TurnEndData),
    Action(ActionData),
    Decision(DecisionEventData),
    Text(TextEventData),
    ToolStart(ToolStartData),
    ToolOutput(ToolOutputData),
    ToolEnd(ToolRecord),
    Input(InputData),
    End(EndData),
}

impl EventBody {
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Start(_) => "start",
            Self::Turn(_) => "turn",
            Self::TurnEnd(_) => "turn_end",
            Self::Action(_) => "action",
            Self::Decision(_) => "decision",
            Self::Text(_) => "text",
            Self::ToolStart(_) => "tool_start",
            Self::ToolOutput(_) => "tool_output",
            Self::ToolEnd(_) => "tool_end",
            Self::Input(_) => "input",
            Self::End(_) => "end",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessEvent {
    #[serde(flatten)]
    pub body: EventBody,
    pub run_id: String,
    pub timestamp: String,
    pub elapsed_ms: u64,
    pub turn: u64,
}

impl Serialize for HarnessEvent {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut event = serializer.serialize_struct("HarnessEvent", 6)?;
        event.serialize_field("type", self.body.name())?;
        event.serialize_field("runId", &self.run_id)?;
        event.serialize_field("timestamp", &self.timestamp)?;
        event.serialize_field("elapsedMs", &self.elapsed_ms)?;
        event.serialize_field("turn", &self.turn)?;
        match &self.body {
            EventBody::Start(data) => event.serialize_field("data", data)?,
            EventBody::Turn(data) => event.serialize_field("data", data)?,
            EventBody::TurnEnd(data) => event.serialize_field("data", data)?,
            EventBody::Decision(data) => event.serialize_field("data", data)?,
            EventBody::Action(data) => event.serialize_field("data", data)?,
            EventBody::Text(data) => event.serialize_field("data", data)?,
            EventBody::ToolStart(data) => event.serialize_field("data", data)?,
            EventBody::ToolOutput(data) => event.serialize_field("data", data)?,
            EventBody::ToolEnd(data) => event.serialize_field("data", data)?,
            EventBody::Input(data) => event.serialize_field("data", data)?,
            EventBody::End(data) => event.serialize_field("data", data)?,
        }
        event.end()
    }
}

#[must_use]
pub fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number
            .as_f64()
            .map_or_else(|| number.to_string(), |float| num(float).to_string()),
        Value::Null => "null".to_owned(),
        other => other.to_string(),
    }
}

pub fn uuid_v4() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| Error::failed(error.to_string()))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    ))
}
