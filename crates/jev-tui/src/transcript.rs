use crate::diff::{DiffLine, diff_lines};
use jev_core::types::{
    DecisionOption, Decoder, EventBody, HarnessEvent, JsonObject, Limits, RunStatus, TextChange,
    ToolArgs, ToolRecord, ToolResult, Usage, string_of,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub const RING: usize = 20;
pub const OUTPUT_LINES: usize = 6;
const SOURCE_LINES: usize = 8;
const PATH_LINES: usize = 8;
const COMMAND_LINES: usize = 40;
const FACTS: usize = 12;

#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    Permission { tool: String, args: ToolArgs },
    PermissionResult { tool: String, allowed: bool },
    HostCommand { command: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Pending,
    Awaiting,
    Generating,
    Running,
    Done,
    Failed,
    Denied,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Body {
    Source {
        path: String,
        lines: Vec<String>,
        remaining: usize,
        hint: String,
    },
    Diff {
        path: String,
        hunk: Vec<DiffLine>,
    },
    Output {
        lines: Vec<String>,
        remaining: usize,
    },
    Paths {
        paths: Vec<String>,
        remaining: usize,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolItem {
    pub turn: u64,
    pub status: ToolStatus,
    pub tool: String,
    pub target: String,
    pub body: Option<Body>,
    pub started_ms: u64,
    pub duration_ms: Option<u64>,
    pub requests: u64,
    pub exit_code: Option<i64>,
    pub host: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub turn: u64,
    pub choice: String,
    pub confidence: Option<f64>,
    pub options: Vec<DecisionOption>,
    pub low_confidence: bool,
    pub field: Option<String>,
    pub slot: Option<String>,
    pub unit: Option<String>,
    pub candidate: Option<u64>,
    pub decision_id: Option<u64>,
    pub wave: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub run_id: String,
    pub status: RunStatus,
    pub reason: String,
    pub facts: Vec<String>,
    pub omitted: usize,
    pub turns: u64,
    pub requests: u64,
    pub limits: Option<Limits>,
    pub usage: Usage,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Plain,
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Prompt(String),
    Resume(String),
    Tool(ToolItem),
    Turn { turn: u64, files: u64, plan: String },
    Update(String),
    Trace(Vec<Decision>),
    Summary(Box<Summary>),
    Note { text: String, tone: Tone },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Grid {
    pub round: u64,
    pub columns: u64,
    pub cells: Vec<Option<String>>,
    pub completed: u64,
    pub total: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Live {
    pub card: ToolItem,
    pub path: Option<String>,
    pub field: Option<String>,
    pub source: Option<String>,
    pub slot: Option<String>,
    pub production: Option<String>,
    pub unit: Option<String>,
    pub candidate: Option<u64>,
    pub decision: Option<Decision>,
    pub latest: HashMap<String, Decision>,
    pub output: String,
    pub search: Option<String>,
    pub grid: Option<Grid>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Transcript {
    pub schema: Option<u64>,
    pub items: Vec<Item>,
    pub live: Option<Live>,
    pub decisions: Vec<Decision>,
    pub requests: u64,
    pub files: Vec<String>,
    pub turn: u64,
    pub elapsed_ms: u64,
    pub limits: Option<Limits>,
    pub records: Vec<ToolRecord>,
    pub waves: HashSet<u64>,
}

fn lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    text.strip_suffix('\n')
        .unwrap_or(text)
        .split('\n')
        .map(str::to_owned)
        .collect()
}

fn clip<T>(mut all: Vec<T>, max: usize) -> (Vec<T>, usize) {
    let remaining = all.len().saturating_sub(max);
    all.truncate(max);
    (all, remaining)
}

fn arg(args: &ToolArgs, key: &str) -> String {
    args.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn data_paths(data: Option<&JsonObject>) -> Option<Vec<String>> {
    let paths = data?.get("paths")?.as_array()?;
    Some(
        paths
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
    )
}

fn target(tool: &str, args: &ToolArgs, data: Option<&JsonObject>) -> String {
    match tool {
        "bash" => arg(args, "command"),
        "write_files" => {
            data_paths(data).map_or_else(String::new, |paths| format!("{} files", paths.len()))
        }
        "set_plan" => "plan".to_owned(),
        _ => arg(args, "path"),
    }
}

fn body(record: &ToolRecord, streamed: &str) -> Body {
    let (tool, args, result) = (record.tool.as_str(), &record.args, &record.result);
    if result.ok && tool == "write_file" {
        let path = arg(args, "path");
        let (lines, remaining) = clip(lines(&arg(args, "content")), SOURCE_LINES);
        return Body::Source {
            hint: format!("/show {path}"),
            path,
            lines,
            remaining,
        };
    }
    if result.ok && tool == "edit_file" {
        return Body::Diff {
            path: arg(args, "path"),
            hunk: diff_lines(&arg(args, "old_text"), &arg(args, "new_text"), 2),
        };
    }
    if result.ok && tool == "write_files" {
        let (paths, remaining) = clip(
            data_paths(result.data.as_ref()).unwrap_or_default(),
            PATH_LINES,
        );
        return Body::Paths { paths, remaining };
    }
    let text = if tool == "bash" && !streamed.is_empty() {
        streamed
    } else {
        &result.output
    };
    let (lines, remaining) = clip(lines(text), OUTPUT_LINES);
    Body::Output { lines, remaining }
}

fn written_paths(record: &ToolRecord) -> Vec<String> {
    if !record.result.ok {
        return Vec::new();
    }
    match record.tool.as_str() {
        "write_file" | "edit_file" => record
            .args
            .get("path")
            .and_then(Value::as_str)
            .map(|path| vec![path.to_owned()])
            .unwrap_or_default(),
        "write_files" => data_paths(record.result.data.as_ref()).unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn low_confidence(options: &[DecisionOption], confidence: Option<f64>) -> bool {
    confidence.is_some_and(|value| value < 0.5)
        || matches!(options, [first, second, ..] if first.probability - second.probability < 0.1)
}

fn card(turn: u64, tool: &str, started_ms: u64, args: &ToolArgs, status: ToolStatus) -> ToolItem {
    ToolItem {
        turn,
        status,
        tool: tool.to_owned(),
        target: target(tool, args, None),
        body: None,
        started_ms,
        duration_ms: None,
        requests: 0,
        exit_code: None,
        host: false,
    }
}

fn pair_key(
    decision_id: Option<u64>,
    field: Option<&str>,
    unit: Option<&str>,
    candidate: Option<u64>,
) -> String {
    decision_id.map_or_else(
        || {
            format!(
                "{}|{}|{}",
                field.unwrap_or_default(),
                unit.unwrap_or_default(),
                candidate.map(|value| value.to_string()).unwrap_or_default()
            )
        },
        |id| format!("#{id}"),
    )
}

impl Decision {
    fn key(&self) -> String {
        pair_key(
            self.decision_id,
            self.field.as_deref(),
            self.unit.as_deref(),
            self.candidate,
        )
    }
}

pub fn pct(value: f64) -> String {
    format!("{}%", (value * 100.0).round())
}

pub fn decision_head(decision: &Decision) -> Vec<String> {
    let slot = decision
        .slot
        .as_deref()
        .or(decision.field.as_deref())
        .unwrap_or("action");
    let mut head = vec![format!("{slot} → {}", decision.choice)];
    if let Some(first) = decision.options.first() {
        head.push(pct(first.probability));
    }
    if decision.low_confidence {
        head.push("low confidence".to_owned());
    }
    head
}

pub fn summary_facts(records: &[ToolRecord]) -> Vec<String> {
    let mut facts: Vec<String> = Vec::new();
    let mut add = |fact: String| {
        if !facts.contains(&fact) {
            facts.push(fact);
        }
    };
    for record in records.iter().filter(|record| record.result.ok) {
        let path = || string_of(record.args.get("path"));
        match record.tool.as_str() {
            "write_file" => add(format!("Wrote {}.", path())),
            "write_files" => {
                for path in data_paths(record.result.data.as_ref()).unwrap_or_default() {
                    add(format!("Wrote {path}."));
                }
            }
            "edit_file" => add(format!("Edited {}.", path())),
            "read_file" => add(format!("Read {}.", path())),
            "list_files" => add(format!("Listed {}.", path())),
            "set_plan" => {}
            "bash" => {
                let code = record
                    .result
                    .data
                    .as_ref()
                    .and_then(|data| data.get("exitCode"))
                    .map_or_else(|| "unknown".to_owned(), |value| string_of(Some(value)));
                add(format!("Bash exited with code {code}."));
            }
            tool => add(format!(
                "Ran {tool}: {}",
                record.result.output.chars().take(200).collect::<String>()
            )),
        }
    }
    facts
}

fn completion_summary(facts: &[String]) -> String {
    if facts.is_empty() {
        return "Jev reported completion; no external tool actions were performed.".to_owned();
    }
    let mut text = facts
        .iter()
        .take(FACTS)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    if facts.len() > FACTS {
        text.push_str(&format!(
            "\n{} additional outcomes are in the run log.",
            facts.len() - FACTS
        ));
    }
    text
}

impl Transcript {
    pub fn new() -> Self {
        Self::default()
    }

    fn live_for(&self, card: ToolItem) -> Live {
        Live {
            card,
            path: None,
            field: None,
            source: None,
            slot: None,
            production: None,
            unit: None,
            candidate: None,
            decision: None,
            latest: self
                .live
                .as_ref()
                .map(|live| live.latest.clone())
                .unwrap_or_default(),
            output: String::new(),
            search: None,
            grid: None,
        }
    }

    pub fn note(&mut self, text: impl Into<String>, tone: Tone) {
        self.items.push(Item::Note {
            text: text.into(),
            tone,
        });
    }

    pub fn trace(&mut self, count: usize) {
        let start = self.decisions.len().saturating_sub(count);
        self.items
            .push(Item::Trace(self.decisions[start..].to_vec()));
    }

    pub fn strip(&self) -> String {
        let live = self.live.as_ref();
        let decision = live.and_then(|live| live.decision.as_ref());
        match (decision, live.and_then(|live| live.grid.as_ref())) {
            (None, Some(grid)) => format!(
                "grid · round {} · {}/{} cells · {} req",
                grid.round, grid.completed, grid.total, self.requests
            ),
            (None, None) => "choosing…".to_owned(),
            (Some(decision), _) => {
                let mut head = decision_head(decision);
                head.push(format!("{} req", self.requests));
                head.join(" · ")
            }
        }
    }

    pub fn apply(&mut self, event: &HarnessEvent) {
        let at = event.elapsed_ms;
        self.turn = event.turn;
        self.elapsed_ms = at;
        match &event.body {
            EventBody::Start(data) => {
                let repeated = self
                    .items
                    .iter()
                    .any(|item| matches!(item, Item::Prompt(_)));
                self.schema = Some(data.schema);
                self.limits = Some(data.limits.clone());
                self.requests += data.resume.as_ref().map_or(0, |resume| resume.requests);
                if !repeated {
                    self.items.push(Item::Prompt(data.prompt.clone()));
                }
                match &data.resume {
                    Some(resume) => self.items.push(Item::Resume(format!(
                        "resumed from {} at turn {} with {} requests carried",
                        resume.from,
                        resume.turns + 1,
                        resume.requests
                    ))),
                    None if repeated => self.items.push(Item::Resume(
                        "the run continued from an earlier journal".to_owned(),
                    )),
                    None => {}
                }
            }
            EventBody::Turn(data) => self.items.push(Item::Turn {
                turn: event.turn,
                files: data.files,
                plan: data.plan.clone(),
            }),
            EventBody::TurnEnd(_) => {}
            EventBody::Input(data) => self.items.push(Item::Update(data.instruction.clone())),
            EventBody::Action(data) => {
                let card = card(
                    event.turn,
                    &data.tool,
                    at,
                    &JsonObject::new(),
                    ToolStatus::Pending,
                );
                self.live = Some(self.live_for(card));
            }
            EventBody::Decision(data) => self.decision(event.turn, data),
            EventBody::Text(data) => self.text(event.turn, at, data),
            EventBody::ToolStart(data) => {
                let mut live = self.live.take().unwrap_or_else(|| {
                    self.live_for(card(
                        event.turn,
                        &data.tool,
                        at,
                        &data.args,
                        ToolStatus::Pending,
                    ))
                });
                live.card.status = ToolStatus::Running;
                live.card.target = target(&data.tool, &data.args, None);
                live.card.started_ms = at;
                self.live = Some(live);
            }
            EventBody::ToolOutput(data) => {
                if let Some(live) = &mut self.live {
                    live.output.push_str(&data.text);
                }
            }
            EventBody::ToolEnd(record) => self.finish(record, at),
            EventBody::End(data) => {
                self.live = None;
                let facts = summary_facts(&self.records);
                let stated = completion_summary(&facts);
                let reason = data
                    .summary
                    .strip_prefix(stated.as_str())
                    .map_or_else(|| data.summary.clone(), |rest| rest.trim().to_owned());
                self.items.push(Item::Summary(Box::new(Summary {
                    run_id: event.run_id.clone(),
                    status: data.status,
                    reason,
                    omitted: facts.len().saturating_sub(FACTS),
                    facts: facts.into_iter().take(FACTS).collect(),
                    turns: data.turns,
                    requests: data.requests,
                    limits: self.limits.clone(),
                    usage: data.usage,
                    duration_ms: data.duration_ms,
                })));
            }
        }
    }

    fn decision(&mut self, turn: u64, data: &jev_core::types::DecisionEventData) {
        let counted = data.wave.is_none_or(|wave| !self.waves.contains(&wave));
        if counted {
            self.requests += 1;
            if let Some(wave) = data.wave {
                self.waves.insert(wave);
            }
        }
        if let Some(live) = &mut self.live
            && counted
        {
            live.card.requests += 1;
        }
        let Some(choice) = &data.choice else {
            return;
        };
        let options = data.options.clone().unwrap_or_default();
        let identity = &data.identity;
        let decision = Decision {
            turn,
            choice: choice.clone(),
            confidence: data.confidence,
            low_confidence: low_confidence(&options, data.confidence),
            options,
            field: identity.field.clone(),
            slot: identity.slot.clone(),
            unit: identity.unit.clone(),
            candidate: identity.candidate,
            decision_id: data.decision_id,
            wave: data.wave,
        };
        self.decisions.push(decision.clone());
        let excess = self.decisions.len().saturating_sub(RING);
        self.decisions.drain(..excess);
        if let Some(live) = &mut self.live {
            let key = decision.key();
            let mine = live
                .decision
                .as_ref()
                .is_none_or(|current| current.key() == key);
            if mine {
                live.decision = Some(decision.clone());
            }
            live.latest.insert(key, decision);
        }
    }

    fn text(&mut self, turn: u64, at: u64, data: &jev_core::types::TextEventData) {
        let mut live = self.live.take().unwrap_or_else(|| {
            self.live_for(card(
                turn,
                "text",
                at,
                &JsonObject::new(),
                ToolStatus::Pending,
            ))
        });
        live.field = Some(data.field.clone());
        if live.card.status == ToolStatus::Pending {
            live.card.status = ToolStatus::Generating;
        }
        let ast = data.progress.ast.as_ref();
        if data.progress.decoder == Decoder::Search
            && let Some(ast) = ast
        {
            let outcome = if ast.kept == Some(true) {
                "kept".to_owned()
            } else {
                format!(
                    "dropped ({})",
                    ast.reason.as_deref().unwrap_or("scored lower")
                )
            };
            live.search = Some(format!(
                "{} · candidate {} · {outcome}",
                ast.unit.as_deref().unwrap_or(&data.field),
                ast.candidate
                    .map_or_else(|| "?".to_owned(), |value| value.to_string())
            ));
            self.live = Some(live);
            return;
        }
        match &data.change {
            Some(TextChange::Replace { replace }) if data.field == "path" => {
                live.path = Some(replace.clone());
            }
            Some(TextChange::Replace { replace }) => live.source = Some(replace.clone()),
            Some(TextChange::Grid { grid }) => {
                let progress = &grid.progress;
                let total = usize::try_from(progress.total).unwrap_or(0);
                let mut cells = match &live.grid {
                    Some(current) if current.round == progress.round => current.cells.clone(),
                    _ => vec![None; total],
                };
                for cell in &grid.cells {
                    if let Some(slot) = usize::try_from(cell.index)
                        .ok()
                        .and_then(|index| cells.get_mut(index))
                    {
                        *slot = Some(cell.value.clone());
                    }
                }
                let columns = usize::try_from(progress.columns.max(1)).unwrap_or(1);
                live.source = Some(
                    cells
                        .chunks(columns)
                        .map(|row| {
                            row.iter()
                                .map(|cell| cell.as_deref().unwrap_or("·"))
                                .collect::<String>()
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
                live.grid = Some(Grid {
                    round: progress.round,
                    columns: progress.columns,
                    cells,
                    completed: progress.completed,
                    total: progress.total,
                });
            }
            None => {}
        }
        if let Some(ast) = ast {
            live.slot = Some(ast.slot.clone());
            live.production = Some(ast.production.clone());
            live.unit.clone_from(&ast.unit);
            live.candidate = ast.candidate;
            let fallback = pair_key(None, Some(&data.field), ast.unit.as_deref(), ast.candidate);
            let paired = ast
                .decision_id
                .and_then(|id| live.latest.get(&format!("#{id}")))
                .or_else(|| live.latest.get(&fallback))
                .filter(|paired| paired.slot.as_deref() == Some(ast.slot.as_str()))
                .cloned();
            live.decision = Some(paired.unwrap_or_else(|| Decision {
                turn,
                choice: ast.production.clone(),
                confidence: None,
                options: Vec::new(),
                low_confidence: false,
                field: Some(data.field.clone()),
                slot: Some(ast.slot.clone()),
                unit: ast.unit.clone(),
                candidate: ast.candidate,
                decision_id: None,
                wave: None,
            }));
        }
        self.live = Some(live);
    }

    fn finish(&mut self, record: &ToolRecord, at: u64) {
        let live = self.live.take();
        let current = live.as_ref().map_or_else(
            || {
                card(
                    record.turn,
                    &record.tool,
                    at,
                    &record.args,
                    ToolStatus::Pending,
                )
            },
            |live| live.card.clone(),
        );
        let denied = current.status == ToolStatus::Denied
            || (!record.result.ok && record.result.output.starts_with("Host declined"));
        let status = match (denied, record.result.ok) {
            (true, _) => ToolStatus::Denied,
            (false, true) => ToolStatus::Done,
            (false, false) => ToolStatus::Failed,
        };
        let streamed = live.as_ref().map_or("", |live| live.output.as_str());
        let host = current.host;
        self.items.push(Item::Tool(ToolItem {
            status,
            target: target(&record.tool, &record.args, record.result.data.as_ref()),
            body: Some(body(record, streamed)),
            duration_ms: Some(at.saturating_sub(current.started_ms)),
            exit_code: record
                .result
                .data
                .as_ref()
                .and_then(|data| data.get("exitCode"))
                .and_then(Value::as_i64),
            ..current
        }));
        for path in written_paths(record) {
            if !self.files.contains(&path) {
                self.files.push(path);
            }
        }
        if !host {
            self.records.push(record.clone());
        }
    }

    pub fn apply_session(&mut self, event: &SessionEvent) {
        match event {
            SessionEvent::Permission { tool, args } => {
                let mut live = self.live.take().unwrap_or_else(|| {
                    self.live_for(card(
                        self.turn,
                        tool,
                        self.elapsed_ms,
                        &JsonObject::new(),
                        ToolStatus::Pending,
                    ))
                });
                let command = lines(&arg(args, "command"));
                let multiline = tool == "bash" && command.len() > 1;
                if tool == "write_file" || tool == "edit_file" {
                    let record = ToolRecord {
                        turn: self.turn,
                        tool: tool.clone(),
                        args: args.clone(),
                        result: ToolResult::ok(""),
                        repair: None,
                    };
                    live.card.body = Some(match body(&record, "") {
                        Body::Source {
                            path,
                            lines,
                            remaining,
                            ..
                        } => Body::Source {
                            path,
                            lines,
                            remaining,
                            hint: "written after approval".to_owned(),
                        },
                        other => other,
                    });
                }
                live.card.target = if multiline {
                    format!("{} …", command[0])
                } else {
                    target(tool, args, None)
                };
                if multiline {
                    let (lines, remaining) = clip(command, COMMAND_LINES);
                    live.card.body = Some(Body::Output { lines, remaining });
                }
                live.card.status = ToolStatus::Awaiting;
                self.live = Some(live);
            }
            SessionEvent::PermissionResult { allowed, .. } => {
                if let Some(live) = &mut self.live {
                    live.card.status = if *allowed {
                        ToolStatus::Running
                    } else {
                        ToolStatus::Denied
                    };
                }
            }
            SessionEvent::HostCommand { command } => {
                let mut args = JsonObject::new();
                args.insert("command".to_owned(), Value::String(command.clone()));
                let mut card = card(
                    self.turn,
                    "bash",
                    self.elapsed_ms,
                    &args,
                    ToolStatus::Running,
                );
                card.host = true;
                self.live = Some(self.live_for(card));
            }
        }
    }
}

pub fn live_phase(live: &Live) -> String {
    match live.card.status {
        ToolStatus::Generating => {
            format!("generating {}", live.field.as_deref().unwrap_or_default())
                .trim()
                .to_owned()
        }
        ToolStatus::Running => format!("running {}", live.card.tool),
        _ => "deciding".to_owned(),
    }
}
