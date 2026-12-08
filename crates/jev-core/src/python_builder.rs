use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures_util::future::BoxFuture;
use indexmap::{IndexMap, IndexSet};
use jev_sdk::Criteria;
use jev_sdk::client::choice;
use serde_json::{Map, Value, json};

use crate::decision_context::{AstStateInput, PENDING, ast_decision_state};
use crate::decisions::{
    Decisions, PathDecisionRequest, SkipHook, State, WaveQuestionSpec, WaveRequest,
};
use crate::generation::GenerateOptions;
use crate::grid::MAX_GRID_REQUEST_BYTES;
use crate::pattern::Pattern;
use crate::python_ast::is_keyword;
use crate::python_nodes::{
    BUILTINS, Builder, Callable, PythonType, Scope, Symbol, SymbolKind, Vocab, any_member_fits,
    arg, builtin_callable, fits, function_def, member_criteria, module_members, name, node,
};
use crate::python_units::{Peer, UnitRepair, WaveBuilder, WaveQuestion};
use crate::run_context::{DecisionKind, DecisionPathEntry, PythonNode, RunContext, attempt_scope};
use crate::types::{DecisionIdentity, Error, Result, num};
use crate::vocab::string_token_pieces;

const MAX_BLOCK_STATEMENTS: usize = 16;
const MODULES: [&str; 11] = [
    "math",
    "json",
    "sys",
    "os",
    "pathlib",
    "random",
    "datetime",
    "collections",
    "re",
    "itertools",
    "time",
];
const BINARY: [(&str, &str); 7] = [
    ("Add", "addition +"),
    ("Sub", "subtraction -"),
    ("Mult", "multiplication *"),
    ("Div", "division /"),
    ("FloorDiv", "integer division //"),
    ("Mod", "remainder %"),
    ("Pow", "power **"),
];
const COMPARE: [(&str, &str); 7] = [
    ("Eq", "equal =="),
    ("NotEq", "not equal !="),
    ("Lt", "less than <"),
    ("LtE", "less or equal <="),
    ("Gt", "greater than >"),
    ("GtE", "greater or equal >="),
    ("In", "membership in"),
];
static IDENTIFIER: Pattern = Pattern::new(r"^[A-Za-z_][A-Za-z_0-9]*$");
static EXPLICIT_RANGE: Pattern =
    Pattern::new(r"(?i)range\s*\(|\b(?:empty|zero iterations|zero times)\b");

pub type RenderHook =
    Arc<dyn Fn(Vec<PythonNode>) -> BoxFuture<'static, Result<String>> + Send + Sync>;
pub type ReportHook = Arc<dyn Fn(String, StepInfo) -> BoxFuture<'static, Result<()>> + Send + Sync>;

pub struct Shared {
    pub field: String,
    pub target: Option<String>,
    pub options: GenerateOptions,
    pub objective: String,
    pub context: State,
    pub budget: AtomicUsize,
    pub vocab: Vocab,
    pub max_depth: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepInfo {
    pub slot: String,
    pub production: String,
    pub symbols: Vec<String>,
    pub decision_id: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BuilderReplay {
    pub path: Vec<DecisionPathEntry>,
    pub force_id: Option<u64>,
    pub forced: Option<String>,
}

pub struct BuilderInput {
    pub decisions: Decisions,
    pub render: RenderHook,
    pub report: ReportHook,
    pub unit: Option<String>,
    pub peers: Vec<Peer>,
    pub candidate: Option<u64>,
    pub repair: Option<UnitRepair>,
    pub replay: Option<BuilderReplay>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bound {
    Positive,
    Nonzero,
}

#[derive(Clone, Debug)]
struct Site {
    slot: String,
    depth: usize,
    bound: Option<Bound>,
    calls: usize,
    expect: Option<PythonType>,
}

impl Site {
    fn new(slot: impl Into<String>, depth: usize, calls: usize) -> Self {
        Self {
            slot: slot.into(),
            depth,
            bound: None,
            calls,
            expect: None,
        }
    }
}

struct Plan {
    criteria: Criteria,
    values: Vec<String>,
    callees: Vec<String>,
    receivers: Vec<String>,
}

struct Prepared {
    slot: String,
    criteria: Criteria,
    values: Option<Vec<Value>>,
    kind: DecisionKind,
}

impl Prepared {
    fn decode(&self, label: &str) -> Result<Value> {
        match &self.values {
            None => Ok(Value::from(label)),
            Some(values) => indexed(values, label, "value_")
                .cloned()
                .map_err(|_| Error::failed(format!("Invalid Python AST terminal: {label}"))),
        }
    }
}

pub struct AstBuilder {
    shared: Arc<Shared>,
    input: BuilderInput,
    run_context: RunContext,
    path_scope: String,
    reference_forbidden: HashSet<String>,
    callee_forbidden: HashSet<String>,
    replay_index: AtomicUsize,
    draft: Mutex<Value>,
}

#[must_use]
pub fn visible(scope: &Scope<'_>) -> Vec<String> {
    let mut names: IndexSet<String> = scope.names.keys().cloned().collect();
    match scope.parent {
        Some(parent) => names.extend(visible(parent)),
        None => names.extend(BUILTINS.iter().map(|(id, _)| (*id).to_owned())),
    }
    names.into_iter().collect()
}

fn builtin_symbol(callable: &Callable) -> Symbol {
    Symbol {
        kind: SymbolKind::Builtin,
        arity: None,
        params: (!callable.params.is_empty()).then_some(callable.params),
    }
}

#[must_use]
pub fn symbol_table(scope: &Scope<'_>) -> IndexMap<String, Symbol> {
    let mut table = match scope.parent {
        Some(parent) => symbol_table(parent),
        None => BUILTINS
            .iter()
            .map(|(id, callable)| ((*id).to_owned(), builtin_symbol(callable)))
            .collect(),
    };
    table.extend(
        scope
            .names
            .iter()
            .map(|(id, symbol)| (id.clone(), symbol.clone())),
    );
    table
}

fn indexed<'v, T>(items: &'v [T], label: &str, prefix: &str) -> Result<&'v T> {
    label
        .strip_prefix(prefix)
        .and_then(|index| index.parse::<usize>().ok())
        .and_then(|index| items.get(index))
        .ok_or_else(|| Error::failed(format!("Invalid Python AST choice: {label}")))
}

fn named(prefix: &str, values: &[String]) -> Criteria {
    values
        .iter()
        .enumerate()
        .map(|(index, value)| (format!("{prefix}_{index}"), value.clone()))
        .collect()
}

fn labels(values: &[Value]) -> Criteria {
    values
        .iter()
        .enumerate()
        .map(|(index, value)| (format!("value_{index}"), value.to_string()))
        .collect()
}

fn described(pairs: &[(&str, &str)]) -> Criteria {
    pairs
        .iter()
        .map(|(key, text)| ((*key).to_owned(), (*text).to_owned()))
        .collect()
}

fn criteria_map(criteria: &Criteria) -> Map<String, Value> {
    criteria
        .iter()
        .map(|(key, text)| (key.clone(), Value::from(text.as_str())))
        .collect()
}

fn instruction(slot: &str) -> String {
    format!(
        "Choose the next valid Python AST production for {slot}. The rendered source marks the slot being filled with {PENDING}. Satisfy the objective with the smallest sufficient program. Complete the current slot only; do not add unrequested behavior."
    )
}

fn hole() -> PythonNode {
    node("Hole", json!({}))
}

fn load() -> PythonNode {
    node("Load", json!({}))
}

fn text_of(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

fn count_of(label: &str) -> Result<u64> {
    label
        .parse()
        .map_err(|_| Error::failed(format!("Expected a count, got {label}.")))
}

const fn within(bound: Option<Bound>, value: f64) -> bool {
    match bound {
        Some(Bound::Positive) => value > 0.0,
        Some(Bound::Nonzero) => value != 0.0,
        None => true,
    }
}

pub fn create_builder(shared: Arc<Shared>, input: BuilderInput) -> Result<AstBuilder> {
    let run_context = shared
        .options
        .context
        .clone()
        .unwrap_or_else(|| input.decisions.run_context().clone());
    let path_scope = attempt_scope(
        &shared.field,
        input.unit.as_deref(),
        input.candidate,
        shared.target.as_deref(),
    );
    let forbidden = |reason: &str| -> HashSet<String> {
        input
            .repair
            .as_ref()
            .filter(|repair| repair.reason == reason)
            .and_then(|repair| repair.symbol.clone())
            .into_iter()
            .collect()
    };
    let reference_forbidden = forbidden("undefined");
    let callee_forbidden = forbidden("arity");
    if input.replay.is_none() {
        run_context.begin_attempt(&path_scope)?;
    }
    Ok(AstBuilder {
        shared,
        input,
        run_context,
        path_scope,
        reference_forbidden,
        callee_forbidden,
        replay_index: AtomicUsize::new(0),
        draft: Mutex::new(Value::Array(Vec::new())),
    })
}

impl AstBuilder {
    pub fn set_peers(&mut self, peers: Vec<Peer>) {
        self.input.peers = peers;
    }

    fn draft(&self) -> MutexGuard<'_, Value> {
        self.draft.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn snapshot(&self) -> Vec<PythonNode> {
        match &*self.draft() {
            Value::Array(items) => items.clone(),
            _ => Vec::new(),
        }
    }

    fn get(&self, pointer: &str) -> Value {
        self.draft()
            .pointer(pointer)
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn set(&self, pointer: &str, value: PythonNode) {
        if let Some(slot) = self.draft().pointer_mut(pointer) {
            *slot = value;
        }
    }

    fn push(&self, pointer: &str, value: PythonNode) -> Result<String> {
        let mut draft = self.draft();
        let Some(Value::Array(items)) = draft.pointer_mut(pointer) else {
            return Err(Error::failed(format!(
                "Missing Python AST list at {pointer}."
            )));
        };
        items.push(value);
        Ok(format!("{pointer}/{}", items.len() - 1))
    }

    fn pop(&self, pointer: &str) {
        if let Some(Value::Array(items)) = self.draft().pointer_mut(pointer) {
            items.pop();
        }
    }

    fn items(&self, pointer: &str) -> Vec<Value> {
        match self.get(pointer) {
            Value::Array(items) => items,
            _ => Vec::new(),
        }
    }

    fn spend(&self, count: usize) -> Result<()> {
        let step = self.shared.budget.fetch_add(count, Ordering::SeqCst) + count;
        let max = self.shared.options.max_steps;
        if step > max {
            return Err(Error::limit(format!(
                "Python AST production budget exhausted ({max})."
            )));
        }
        Ok(())
    }

    fn replayed(&self, replay: &BuilderReplay, slot: &str, criteria: &Criteria) -> Result<String> {
        let index = self.replay_index.fetch_add(1, Ordering::SeqCst);
        let entry = replay
            .path
            .get(index)
            .filter(|entry| entry.question_key == slot)
            .ok_or_else(|| {
                Error::failed(format!(
                    "Replay path does not match the {slot} decision at {index}: {:?}.",
                    replay.path.get(index).map(|entry| &entry.question_key)
                ))
            })?;
        let selected = match (&replay.forced, replay.force_id) {
            (Some(forced), Some(id)) if id == entry.decision_id => forced.clone(),
            _ => entry.chosen.clone(),
        };
        if !criteria.contains_key(&selected) {
            return Err(Error::failed(format!(
                "Replay answer {selected} is not a valid production for {slot}."
            )));
        }
        Ok(selected)
    }

    fn core(
        &self,
        slot: Option<&str>,
        scope: &Scope<'_>,
        symbols: &[String],
        depth: usize,
    ) -> Map<String, Value> {
        let mut core = Map::new();
        core.insert("field".to_owned(), json!(self.shared.field));
        core.insert("phase".to_owned(), json!("ast"));
        if let Some(slot) = slot {
            core.insert("slot".to_owned(), json!(slot));
        }
        if let Some(unit) = &self.input.unit {
            core.insert("unit".to_owned(), json!(unit));
        }
        if let Some(candidate) = self.input.candidate {
            core.insert("candidate".to_owned(), json!(candidate));
        }
        if !self.input.peers.is_empty() {
            core.insert("peers".to_owned(), json!(self.input.peers));
        }
        core.insert("symbols".to_owned(), json!(symbols));
        core.insert("symbolTable".to_owned(), json!(symbol_table(scope)));
        if let Some(repair) = &self.input.repair {
            core.insert("repair".to_owned(), json!(repair));
        }
        let step = self.shared.budget.load(Ordering::SeqCst);
        core.insert(
            "constraints".to_owned(),
            json!({
                "depth": depth,
                "maxDepth": self.shared.max_depth,
                "inFunction": scope.function,
                "inLoop": scope.looping,
                "remainingSteps": self.shared.options.max_steps.saturating_sub(step),
            }),
        );
        core
    }

    fn state(&self, preview: &str, core: Map<String, Value>, questions: &Value) -> State {
        ast_decision_state(&AstStateInput {
            objective: &self.shared.objective,
            context: &self.shared.context,
            preview,
            core,
            questions,
            cap: MAX_GRID_REQUEST_BYTES,
        })
    }

    async fn preview(&self) -> Result<String> {
        (self.input.render)(self.snapshot()).await
    }

    async fn report(&self, preview: &str, info: StepInfo) -> Result<()> {
        (self.input.report)(preview.to_owned(), info).await
    }

    fn skip_hook(&self) -> SkipHook {
        let options = self.shared.options.clone();
        Arc::new(
            move |question: String, detail: String| -> BoxFuture<'static, Result<()>> {
                let options = options.clone();
                Box::pin(async move {
                    options
                        .note(format!(
                            "Wave question {question} was skipped after a provider rejection and asked singly ({detail})."
                        ))
                        .await
                })
            },
        )
    }

    async fn choose(
        &self,
        slot: &str,
        scope: &Scope<'_>,
        criteria: Criteria,
        depth: usize,
        kind: DecisionKind,
    ) -> Result<String> {
        self.input.decisions.throw_if_aborted()?;
        self.spend(1)?;
        let Some(first) = criteria.keys().next().cloned() else {
            return Err(Error::failed(format!(
                "No valid Python AST production for {slot}."
            )));
        };
        if let Some(replay) = &self.input.replay {
            if criteria.len() == 1 {
                return Ok(first);
            }
            return self.replayed(replay, slot, &criteria);
        }
        let preview = self.preview().await?;
        let symbols = visible(scope);
        let (selected, decision_id) = if criteria.len() == 1 {
            (first, None)
        } else {
            let instruction = instruction(slot);
            let questions = json!({ "selection": choice(&instruction, &criteria_map(&criteria)) });
            let core = self.core(Some(slot), scope, &symbols, depth);
            let state = self.state(&preview, core, &questions);
            let request = PathDecisionRequest {
                scope: self.path_scope.clone(),
                question_key: slot.to_owned(),
                kind: Some(kind),
                context: Some(self.run_context.clone()),
                answers: Some(criteria.clone()),
                ..PathDecisionRequest::default()
            };
            let answer = self
                .input
                .decisions
                .choose_with_alternatives(&state, &instruction, &criteria, &request)
                .await?;
            (answer.choice, Some(answer.decision_id))
        };
        self.report(
            &preview,
            StepInfo {
                slot: slot.to_owned(),
                production: selected.clone(),
                symbols,
                decision_id,
            },
        )
        .await?;
        Ok(selected)
    }

    fn prepare(&self, slot: String, question: WaveQuestion) -> Prepared {
        let values: Vec<Value> = match question {
            WaveQuestion::Production { criteria } => {
                return Prepared {
                    slot,
                    criteria,
                    values: None,
                    kind: DecisionKind::Structural,
                };
            }
            WaveQuestion::Identifier { values, exclude } => values
                .into_iter()
                .filter(|value| {
                    !exclude.contains(value)
                        && !self.reference_forbidden.contains(value)
                        && IDENTIFIER.is_match(value)
                        && !is_keyword(value)
                })
                .map(Value::from)
                .collect(),
            WaveQuestion::Terminal { values } => values,
        };
        Prepared {
            slot,
            criteria: labels(&values),
            values: Some(values),
            kind: DecisionKind::Leaf,
        }
    }

    async fn batch(
        &self,
        requests: IndexMap<String, WaveQuestion>,
        scope: &Scope<'_>,
        depth: usize,
    ) -> Result<IndexMap<String, Value>> {
        self.input.decisions.throw_if_aborted()?;
        let prepared: Vec<Prepared> = requests
            .into_iter()
            .map(|(slot, question)| self.prepare(slot, question))
            .collect();
        self.spend(prepared.len())?;
        let mut answers = IndexMap::new();
        let mut reportable: Vec<(String, String, Option<u64>)> = Vec::new();
        let mut pending = Vec::new();
        for item in prepared {
            let Some(first) = item.criteria.keys().next().cloned() else {
                return Err(Error::failed(format!(
                    "No valid Python AST production for {}.",
                    item.slot
                )));
            };
            if item.criteria.len() == 1 {
                answers.insert(item.slot.clone(), item.decode(&first)?);
                reportable.push((item.slot, first, None));
                continue;
            }
            if let Some(replay) = &self.input.replay {
                let selected = self.replayed(replay, &item.slot, &item.criteria)?;
                answers.insert(item.slot.clone(), item.decode(&selected)?);
                continue;
            }
            pending.push(item);
        }
        if pending.is_empty() && (reportable.is_empty() || self.input.replay.is_some()) {
            return Ok(answers);
        }
        let preview = self.preview().await?;
        let symbols = visible(scope);
        if !pending.is_empty() {
            let questions: Map<String, Value> = pending
                .iter()
                .map(|item| {
                    (
                        item.slot.clone(),
                        choice(&instruction(&item.slot), &criteria_map(&item.criteria)),
                    )
                })
                .collect();
            let core = self.core(None, scope, &symbols, depth);
            let state = self.state(&preview, core, &Value::Object(questions));
            let specs: IndexMap<String, WaveQuestionSpec> = pending
                .iter()
                .map(|item| {
                    (
                        item.slot.clone(),
                        WaveQuestionSpec {
                            instruction: instruction(&item.slot),
                            criteria: item.criteria.clone(),
                            slot: None,
                            kind: Some(item.kind),
                            identity: DecisionIdentity::default(),
                            answer: None,
                            answers: Some(item.criteria.clone()),
                        },
                    )
                })
                .collect();
            let request = WaveRequest {
                scope: self.path_scope.clone(),
                context: Some(self.run_context.clone()),
                kind: Some(DecisionKind::Structural),
                retry_state: None,
                on_skip: Some(self.skip_hook()),
            };
            let result = self
                .input
                .decisions
                .choose_wave(&state, &specs, &request)
                .await?;
            for item in &pending {
                let answer = result.get(&item.slot).ok_or_else(|| {
                    Error::failed(format!("Missing wave answer for {}.", item.slot))
                })?;
                answers.insert(item.slot.clone(), item.decode(&answer.choice)?);
                reportable.push((item.slot.clone(), answer.choice.clone(), answer.decision_id));
            }
        }
        for (slot, production, decision_id) in reportable {
            self.report(
                &preview,
                StepInfo {
                    slot,
                    production,
                    symbols: symbols.clone(),
                    decision_id,
                },
            )
            .await?;
        }
        Ok(answers)
    }

    async fn terminal(&self, slot: &str, scope: &Scope<'_>, values: Vec<Value>) -> Result<Value> {
        let mut criteria = labels(&values);
        if slot == "string" {
            criteria.insert(
                "custom".to_owned(),
                "Compose a different terminal value from valid token choices, staying in AST generation.".to_owned(),
            );
        }
        let selected = self
            .choose(slot, scope, criteria, 0, DecisionKind::Leaf)
            .await?;
        if selected != "custom" {
            return indexed(&values, &selected, "value_").cloned();
        }
        let vocab = &self.shared.vocab;
        let candidates: Vec<String> = vocab.strings.iter().chain(&vocab.pieces).cloned().collect();
        let limit = self.shared.options.max_bytes.min(8000);
        let mut result = String::new();
        let mut last = String::new();
        let mut repeats = 0;
        for _ in 0..32 {
            let offered = string_token_pieces(&result, &vocab.pieces, &candidates);
            let mut criteria: Criteria = offered
                .iter()
                .enumerate()
                .map(|(index, piece)| {
                    (
                        format!("piece_{index}"),
                        Value::from(piece.as_str()).to_string(),
                    )
                })
                .collect();
            if !result.is_empty() || slot == "string" {
                criteria.insert(
                    "end".to_owned(),
                    "This terminal value is complete.".to_owned(),
                );
            }
            let token_slot = format!("{slot}_token:{}", Value::from(result.as_str()));
            let selected = self
                .choose(&token_slot, scope, criteria, 0, DecisionKind::Leaf)
                .await?;
            if selected == "end" {
                return Ok(Value::from(result));
            }
            let piece = indexed(&offered, &selected, "piece_")?;
            repeats = if *piece == last { repeats + 1 } else { 1 };
            last.clone_from(piece);
            result.push_str(piece);
            if result.len() > limit {
                return Err(Error::limit("AST terminal exceeds its byte budget."));
            }
            if repeats >= 3 {
                return Ok(Value::from(result));
            }
        }
        Err(Error::limit(
            "AST terminal token budget exhausted; no grid fallback was used.",
        ))
    }

    async fn name_value(
        &self,
        slot: &str,
        scope: &Scope<'_>,
        exclude: &[String],
    ) -> Result<String> {
        let values = self
            .shared
            .vocab
            .identifiers
            .iter()
            .filter(|value| !exclude.contains(value) && !self.reference_forbidden.contains(*value))
            .map(|value| Value::from(value.as_str()))
            .collect();
        let value = text_of(&self.terminal(slot, scope, values).await?);
        if !IDENTIFIER.is_match(&value) || is_keyword(&value) || exclude.contains(&value) {
            return Err(Error::failed(format!("Invalid Python identifier: {value}")));
        }
        Ok(value)
    }

    fn plan(&self, scope: &Scope<'_>, site: &Site) -> Plan {
        let table = symbol_table(scope);
        let names = visible(scope);
        let kind_of = |id: &str| table.get(id).map(|symbol| symbol.kind);
        let values: Vec<String> = names
            .iter()
            .filter(|id| {
                !matches!(
                    kind_of(id),
                    Some(SymbolKind::Builtin | SymbolKind::Function)
                ) && !self.reference_forbidden.contains(*id)
            })
            .cloned()
            .collect();
        let callees: Vec<String> = names
            .iter()
            .filter(|id| {
                let returns = if kind_of(id) == Some(SymbolKind::Builtin) {
                    builtin_callable(id)
                        .and_then(|callable| callable.returns)
                        .unwrap_or(PythonType::Unknown)
                } else {
                    PythonType::Unknown
                };
                !self.callee_forbidden.contains(*id)
                    && !self.reference_forbidden.contains(*id)
                    && fits(site.expect, returns)
            })
            .cloned()
            .collect();
        let receivers: Vec<String> = names
            .iter()
            .filter(|id| !self.reference_forbidden.contains(*id))
            .cloned()
            .collect();
        let expect = site.expect;
        let deep = site.depth < self.shared.max_depth;
        let mut options: Vec<(&str, &str)> = Vec::new();
        if fits(expect, PythonType::String) {
            options.push(("string", "A literal string."));
        }
        if fits(expect, PythonType::Number) {
            options.push(("number", "A numeric literal."));
        }
        if fits(expect, PythonType::Bool) {
            options.push(("boolean", "True, False or None."));
        }
        if !values.is_empty() {
            options.push((
                "name",
                "Reference an already defined variable, parameter or module.",
            ));
        }
        if deep && fits(expect, PythonType::Number) {
            options.push(("binary", "Combine two expressions with arithmetic."));
        }
        if deep && fits(expect, PythonType::Bool) {
            options.push(("compare", "Compare two expressions."));
        }
        if deep {
            options.push(("attribute", "Read an attribute from a defined object."));
            options.push(("subscript", "Index a defined object."));
        }
        let member = !receivers.is_empty() && any_member_fits(expect);
        if deep && site.calls < 2 && (!callees.is_empty() || member) {
            options.push(("call", "Call a function, such as print, with arguments."));
        }
        let nested = site.slot.starts_with("element_") || site.slot.starts_with("argument_");
        if deep && fits(expect, PythonType::List) && (expect == Some(PythonType::List) || !nested) {
            options.push(("list", "A list of expressions."));
        }
        Plan {
            criteria: described(&options),
            values,
            callees,
            receivers,
        }
    }

    fn callee_criteria(plan: &Plan, expect: Option<PythonType>) -> Criteria {
        let mut criteria = named("name", &plan.callees);
        if !plan.receivers.is_empty() && any_member_fits(expect) {
            criteria.insert(
                "member".to_owned(),
                "Call an attribute or method of an already defined object or module.".to_owned(),
            );
        }
        criteria
    }

    fn expression<'f>(
        &'f self,
        target: String,
        scope: &'f Scope<'f>,
        site: Site,
    ) -> BoxFuture<'f, Result<()>> {
        Box::pin(async move {
            let plan = self.plan(scope, &site);
            let production = self
                .choose(
                    &site.slot,
                    scope,
                    plan.criteria.clone(),
                    site.depth,
                    DecisionKind::Structural,
                )
                .await?;
            self.fill(target, &plan, scope, site, &production).await
        })
    }

    fn fill<'f>(
        &'f self,
        target: String,
        plan: &'f Plan,
        scope: &'f Scope<'f>,
        site: Site,
        production: &'f str,
    ) -> BoxFuture<'f, Result<()>> {
        Box::pin(async move {
            match production {
                "string" => {
                    let values = self
                        .shared
                        .vocab
                        .strings
                        .iter()
                        .map(|value| Value::from(value.as_str()))
                        .collect();
                    let value = text_of(&self.terminal("string", scope, values).await?);
                    self.set(
                        &target,
                        node("Constant", json!({ "value": value, "kind": null })),
                    );
                }
                "number" => {
                    let values = self
                        .shared
                        .vocab
                        .numbers
                        .iter()
                        .copied()
                        .filter(|value| within(site.bound, *value))
                        .map(num)
                        .collect();
                    let value = self
                        .terminal("number", scope, values)
                        .await?
                        .as_f64()
                        .filter(|value| value.is_finite())
                        .ok_or_else(|| Error::failed("Invalid Python number."))?;
                    if !within(site.bound, value) {
                        return Err(Error::failed(
                            "Range bound violates its numeric constraint.",
                        ));
                    }
                    self.set(
                        &target,
                        node("Constant", json!({ "value": num(value), "kind": null })),
                    );
                }
                "boolean" => {
                    let criteria =
                        described(&[("true", "True"), ("false", "False"), ("none", "None")]);
                    let value = match self
                        .choose("singleton", scope, criteria, 0, DecisionKind::Leaf)
                        .await?
                        .as_str()
                    {
                        "none" => Value::Null,
                        selected => Value::Bool(selected == "true"),
                    };
                    self.set(
                        &target,
                        node("Constant", json!({ "value": value, "kind": null })),
                    );
                }
                "name" => {
                    let selected = self
                        .choose(
                            "reference",
                            scope,
                            named("name", &plan.values),
                            0,
                            DecisionKind::Leaf,
                        )
                        .await?;
                    let id = indexed(&plan.values, &selected, "name_")?;
                    self.set(&target, name(id, false));
                }
                "call" => self.call(target, plan, scope, site).await?,
                "binary" | "compare" => self.operator(target, scope, site, production).await?,
                "list" => {
                    self.set(&target, node("List", json!({ "elts": [], "ctx": load() })));
                    let criteria = described(&[
                        ("0", "Empty list."),
                        ("1", "One element."),
                        ("2", "Two elements."),
                        ("3", "Three elements."),
                    ]);
                    let count = count_of(
                        &self
                            .choose(
                                "element_count",
                                scope,
                                criteria,
                                0,
                                DecisionKind::Structural,
                            )
                            .await?,
                    )?;
                    for i in 0..count {
                        let pointer = self.push(&format!("{target}/elts"), hole())?;
                        let element = Site::new(format!("element_{i}"), site.depth + 1, site.calls);
                        self.expression(pointer, scope, element).await?;
                    }
                }
                "attribute" => {
                    let attr = self.name_value("attribute_name", scope, &[]).await?;
                    self.set(
                        &target,
                        node(
                            "Attribute",
                            json!({ "value": hole(), "attr": attr, "ctx": load() }),
                        ),
                    );
                    let object = Site::new("object", site.depth + 1, 0);
                    self.expression(format!("{target}/value"), scope, object)
                        .await?;
                }
                _ => {
                    self.set(
                        &target,
                        node(
                            "Subscript",
                            json!({ "value": hole(), "slice": hole(), "ctx": load() }),
                        ),
                    );
                    let object = Site::new("object", site.depth + 1, 0);
                    self.expression(format!("{target}/value"), scope, object)
                        .await?;
                    let index = Site::new("index", site.depth + 1, 0);
                    self.expression(format!("{target}/slice"), scope, index)
                        .await?;
                }
            }
            Ok(())
        })
    }

    async fn call(&self, target: String, plan: &Plan, scope: &Scope<'_>, site: Site) -> Result<()> {
        self.set(
            &target,
            node(
                "Call",
                json!({ "func": hole(), "args": [], "keywords": [] }),
            ),
        );
        let func = format!("{target}/func");
        let selected = self
            .choose(
                "callee",
                scope,
                Self::callee_criteria(plan, site.expect),
                0,
                DecisionKind::Structural,
            )
            .await?;
        let (counts, params) = if selected == "member" {
            let receiver = self
                .choose(
                    "receiver",
                    scope,
                    named("name", &plan.receivers),
                    0,
                    DecisionKind::Leaf,
                )
                .await?;
            let receiver = indexed(&plan.receivers, &receiver, "name_")?.clone();
            if let Some(members) = module_members(&receiver) {
                let member = self
                    .choose(
                        "member",
                        scope,
                        member_criteria(&receiver, site.expect),
                        0,
                        DecisionKind::Structural,
                    )
                    .await?;
                let callable = members
                    .iter()
                    .find(|(id, _)| *id == member)
                    .map(|(_, callable)| callable)
                    .ok_or_else(|| Error::failed(format!("Unknown member {receiver}.{member}.")))?;
                self.set(
                    &func,
                    node(
                        "Attribute",
                        json!({ "value": name(&receiver, false), "attr": member, "ctx": load() }),
                    ),
                );
                (Some(callable.arity.to_vec()), Some(callable.params))
            } else {
                let attr = self.name_value("method_name", scope, &[]).await?;
                self.set(
                    &func,
                    node(
                        "Attribute",
                        json!({ "value": name(&receiver, false), "attr": attr, "ctx": load() }),
                    ),
                );
                (None, None)
            }
        } else {
            let id = indexed(&plan.callees, &selected, "name_")?.clone();
            self.set(&func, name(&id, false));
            let table = symbol_table(scope);
            let symbol = table.get(&id);
            let builtin = symbol.is_some_and(|symbol| symbol.kind == SymbolKind::Builtin);
            let counts = symbol.and_then(|symbol| symbol.arity).map_or_else(
                || {
                    builtin
                        .then(|| builtin_callable(&id).map(|callable| callable.arity.to_vec()))
                        .flatten()
                },
                |arity| Some(vec![arity]),
            );
            let params = symbol.filter(|_| builtin).and_then(|symbol| symbol.params);
            (counts, params)
        };
        self.arguments(&target, counts, params, scope, &site).await
    }

    async fn arguments(
        &self,
        target: &str,
        counts: Option<Vec<u64>>,
        params: Option<&'static [PythonType]>,
        scope: &Scope<'_>,
        site: &Site,
    ) -> Result<()> {
        let offered = counts.unwrap_or_else(|| vec![0, 1, 2, 3]);
        let criteria = offered
            .iter()
            .map(|value| (value.to_string(), format!("{value} positional arguments.")))
            .collect();
        let count = count_of(
            &self
                .choose(
                    "argument_count",
                    scope,
                    criteria,
                    0,
                    DecisionKind::Structural,
                )
                .await?,
        )?;
        if count == 0 {
            return Ok(());
        }
        let func = self.get(&format!("{target}/func"));
        let range = func.get("_type").and_then(Value::as_str) == Some("Name")
            && func.get("id").and_then(Value::as_str) == Some("range");
        let explicit_range = EXPLICIT_RANGE.is_match(&self.shared.objective);
        let mut plans = Vec::new();
        for i in 0..count {
            let pointer = self.push(&format!("{target}/args"), hole())?;
            let bound = if range && i == 2 {
                Some(Bound::Nonzero)
            } else if range && !explicit_range && count == 1 {
                Some(Bound::Positive)
            } else {
                None
            };
            let argument = Site {
                slot: format!("argument_{i}"),
                depth: site.depth + 1,
                bound,
                calls: site.calls + 1,
                expect: params
                    .and_then(|params| params.get(usize::try_from(i).ok()?))
                    .copied(),
            };
            let plan = self.plan(scope, &argument);
            plans.push((pointer, argument, plan));
        }
        if plans.len() == 1 {
            for (pointer, argument, _) in plans {
                self.expression(pointer, scope, argument).await?;
            }
            return Ok(());
        }
        let requests = plans
            .iter()
            .map(|(_, argument, plan)| {
                (
                    argument.slot.clone(),
                    WaveQuestion::Production {
                        criteria: plan.criteria.clone(),
                    },
                )
            })
            .collect();
        let selected = self.batch(requests, scope, site.depth + 1).await?;
        for (pointer, argument, plan) in plans {
            let production = selected
                .get(&argument.slot)
                .map(text_of)
                .unwrap_or_default();
            self.fill(pointer, &plan, scope, argument, &production)
                .await?;
        }
        Ok(())
    }

    async fn operator(
        &self,
        target: String,
        scope: &Scope<'_>,
        site: Site,
        production: &str,
    ) -> Result<()> {
        let binary = production == "binary";
        let operators = described(if binary { &BINARY } else { &COMPARE });
        let operator = self
            .choose("operator", scope, operators, 0, DecisionKind::Structural)
            .await?;
        let op = node(&operator, json!({}));
        let (value, right) = if binary {
            (
                node(
                    "BinOp",
                    json!({ "left": hole(), "op": op, "right": hole() }),
                ),
                format!("{target}/right"),
            )
        } else {
            (
                node(
                    "Compare",
                    json!({ "left": hole(), "ops": [op], "comparators": [hole()] }),
                ),
                format!("{target}/comparators/0"),
            )
        };
        self.set(&target, value);
        let left_site = Site::new("left", site.depth + 1, site.calls);
        let right_site = Site::new("right", site.depth + 1, site.calls);
        let left_plan = self.plan(scope, &left_site);
        let right_plan = self.plan(scope, &right_site);
        let requests = IndexMap::from([
            (
                "left".to_owned(),
                WaveQuestion::Production {
                    criteria: left_plan.criteria.clone(),
                },
            ),
            (
                "right".to_owned(),
                WaveQuestion::Production {
                    criteria: right_plan.criteria.clone(),
                },
            ),
        ]);
        let selected = self.batch(requests, scope, site.depth + 1).await?;
        let left_production = selected.get("left").map(text_of).unwrap_or_default();
        let right_production = selected.get("right").map(text_of).unwrap_or_default();
        self.fill(
            format!("{target}/left"),
            &left_plan,
            scope,
            left_site,
            &left_production,
        )
        .await?;
        self.fill(right, &right_plan, scope, right_site, &right_production)
            .await
    }

    fn block_criteria(&self, scope: &Scope<'_>, depth: usize, slot: &str, empty: bool) -> Criteria {
        let mut options: Vec<(&str, &str)> = vec![
            (
                "expr",
                "Evaluate an expression, usually a function call such as print.",
            ),
            ("assign", "Assign a value to a variable."),
        ];
        if empty {
            options.push((
                "pass",
                "An explicit empty statement (pass), for a required empty block.",
            ));
        }
        if !empty || (slot == "module_body" && self.shared.options.allow_empty) {
            options.push((
                "finish",
                "This block satisfies its required behavior; finish it now.",
            ));
        }
        if scope.function {
            options.push(("return", "Return a value from this function."));
        }
        if scope.looping {
            options.push(("break", "Break from the enclosing loop."));
            options.push(("continue", "Continue the enclosing loop."));
        }
        if depth < self.shared.max_depth {
            options.extend([
                ("function", "Define a named function."),
                ("if", "Conditional statement."),
                ("for", "For loop over an iterable."),
                ("while", "While loop."),
                ("import", "Import a Python standard library module."),
            ]);
        }
        let forced = self
            .input
            .repair
            .as_ref()
            .is_some_and(|repair| repair.reason == "return")
            && scope.function
            && slot == "function_body"
            && empty;
        if forced {
            return described(&[("return", "Return a value from this function.")]);
        }
        described(&options)
    }

    fn block_at<'f, 's: 'f>(
        &'f self,
        body: String,
        scope: &'f mut Scope<'s>,
        depth: usize,
        slot: &'f str,
    ) -> BoxFuture<'f, Result<()>> {
        Box::pin(async move {
            let mut dups = 0;
            loop {
                let length = self.items(&body).len();
                if length >= MAX_BLOCK_STATEMENTS {
                    return Ok(());
                }
                let criteria = self.block_criteria(scope, depth, slot, length == 0);
                let statement = self.push(&body, hole())?;
                let production = self
                    .choose(slot, scope, criteria, depth, DecisionKind::Structural)
                    .await?;
                if production == "finish" {
                    self.pop(&body);
                    return Ok(());
                }
                if self.statement(statement, scope, depth, &production).await? {
                    return Ok(());
                }
                let items = self.items(&body);
                if items.len() > 1 && items[items.len() - 1] == items[items.len() - 2] {
                    self.pop(&body);
                    dups += 1;
                    if dups >= 2 {
                        return Ok(());
                    }
                }
            }
        })
    }

    fn statement<'f, 's: 'f>(
        &'f self,
        statement: String,
        scope: &'f mut Scope<'s>,
        depth: usize,
        production: &'f str,
    ) -> BoxFuture<'f, Result<bool>> {
        Box::pin(async move {
            let value = format!("{statement}/value");
            match production {
                "expr" | "return" => {
                    let kind = if production == "expr" {
                        "Expr"
                    } else {
                        "Return"
                    };
                    self.set(&statement, node(kind, json!({ "value": hole() })));
                    self.expression(value, scope, Site::new("expression", depth + 1, 0))
                        .await?;
                    Ok(production == "return")
                }
                "assign" => {
                    let id = self.name_value("assignment_name", scope, &[]).await?;
                    self.set(
                        &statement,
                        node(
                            "Assign",
                            json!({ "targets": [name(&id, true)], "value": hole(), "type_comment": null }),
                        ),
                    );
                    self.expression(value, scope, Site::new("expression", depth + 1, 0))
                        .await?;
                    scope.names.insert(id, Symbol::of(SymbolKind::Variable));
                    Ok(false)
                }
                "pass" => {
                    self.set(&statement, node("Pass", json!({})));
                    Ok(false)
                }
                "break" | "continue" => {
                    let kind = if production == "break" {
                        "Break"
                    } else {
                        "Continue"
                    };
                    self.set(&statement, node(kind, json!({})));
                    Ok(true)
                }
                "import" => {
                    let criteria = MODULES
                        .iter()
                        .map(|module| ((*module).to_owned(), (*module).to_owned()))
                        .collect();
                    let module = self
                        .choose("module", scope, criteria, 0, DecisionKind::Structural)
                        .await?;
                    self.set(
                        &statement,
                        node(
                            "Import",
                            json!({ "names": [node("alias", json!({ "name": module, "asname": null }))] }),
                        ),
                    );
                    scope.names.insert(module, Symbol::of(SymbolKind::Module));
                    Ok(false)
                }
                "function" => {
                    self.function(statement, scope, depth).await?;
                    Ok(false)
                }
                "for" => {
                    let id = self.name_value("loop_variable", scope, &[]).await?;
                    self.set(
                        &statement,
                        node(
                            "For",
                            json!({ "target": name(&id, true), "iter": hole(), "body": [], "orelse": [], "type_comment": null }),
                        ),
                    );
                    self.expression(
                        format!("{statement}/iter"),
                        scope,
                        Site::new("iterable", depth + 1, 0),
                    )
                    .await?;
                    let mut child = Scope {
                        names: IndexMap::from([(id, Symbol::of(SymbolKind::Variable))]),
                        parent: Some(&*scope),
                        function: scope.function,
                        looping: true,
                    };
                    self.block_at(
                        format!("{statement}/body"),
                        &mut child,
                        depth + 1,
                        "loop_body",
                    )
                    .await?;
                    Ok(false)
                }
                _ => {
                    self.branch(statement, scope, depth, production).await?;
                    Ok(false)
                }
            }
        })
    }

    async fn function(&self, statement: String, scope: &mut Scope<'_>, depth: usize) -> Result<()> {
        let id = self.name_value("function_name", scope, &[]).await?;
        self.set(&statement, function_def(&id, Vec::new(), Vec::new()));
        scope
            .names
            .insert(id.clone(), Symbol::of(SymbolKind::Function));
        let criteria = described(&[
            ("0", "No parameters."),
            ("1", "One parameter."),
            ("2", "Two parameters."),
            ("3", "Three parameters."),
        ]);
        let count = count_of(
            &self
                .choose(
                    "parameter_count",
                    scope,
                    criteria,
                    0,
                    DecisionKind::Structural,
                )
                .await?,
        )?;
        let mut names: IndexMap<String, Symbol> = IndexMap::new();
        for i in 0..count {
            let exclude: Vec<String> = names.keys().cloned().collect();
            let child = Scope {
                names: names.clone(),
                parent: Some(&*scope),
                function: true,
                looping: false,
            };
            let parameter = self
                .name_value(&format!("parameter_{i}"), &child, &exclude)
                .await?;
            names.insert(parameter.clone(), Symbol::of(SymbolKind::Parameter));
            self.push(&format!("{statement}/args/args"), arg(&parameter))?;
        }
        scope.names.insert(id, Symbol::function(count));
        let mut child = Scope {
            names,
            parent: Some(&*scope),
            function: true,
            looping: false,
        };
        self.block_at(
            format!("{statement}/body"),
            &mut child,
            depth + 1,
            "function_body",
        )
        .await
    }

    async fn branch(
        &self,
        statement: String,
        scope: &mut Scope<'_>,
        depth: usize,
        production: &str,
    ) -> Result<()> {
        let conditional = production == "if";
        self.set(
            &statement,
            node(
                if conditional { "If" } else { "While" },
                json!({ "test": hole(), "body": [], "orelse": [] }),
            ),
        );
        self.expression(
            format!("{statement}/test"),
            scope,
            Site::new("condition", depth + 1, 0),
        )
        .await?;
        let mut child = Scope {
            names: IndexMap::new(),
            parent: Some(&*scope),
            function: scope.function,
            looping: !conditional || scope.looping,
        };
        let slot = if conditional { "if_body" } else { "loop_body" };
        self.block_at(format!("{statement}/body"), &mut child, depth + 1, slot)
            .await?;
        if !conditional {
            return Ok(());
        }
        let criteria = described(&[
            ("no", "No else branch is required."),
            ("yes", "Add an else branch."),
        ]);
        if self
            .choose("else_branch", scope, criteria, 0, DecisionKind::Structural)
            .await?
            != "yes"
        {
            return Ok(());
        }
        let mut child = Scope {
            names: IndexMap::new(),
            parent: Some(&*scope),
            function: scope.function,
            looping: scope.looping,
        };
        self.block_at(
            format!("{statement}/orelse"),
            &mut child,
            depth + 1,
            "else_body",
        )
        .await
    }
}

impl Builder for AstBuilder {
    async fn pick(&self, slot: &str, scope: &Scope<'_>, criteria: Criteria) -> Result<String> {
        self.choose(slot, scope, criteria, 0, DecisionKind::Structural)
            .await
    }

    async fn identifier(
        &self,
        slot: &str,
        scope: &Scope<'_>,
        exclude: &[String],
    ) -> Result<String> {
        self.name_value(slot, scope, exclude).await
    }

    async fn block(
        &self,
        body: &mut Vec<PythonNode>,
        scope: &Scope<'_>,
        depth: usize,
        slot: &str,
    ) -> Result<()> {
        *self.draft() = Value::Array(std::mem::take(body));
        let mut scope = scope.clone();
        let result = self.block_at(String::new(), &mut scope, depth, slot).await;
        *body = self.snapshot();
        result
    }
}

impl WaveBuilder for AstBuilder {
    async fn wave(
        &self,
        requests: IndexMap<String, WaveQuestion>,
        scope: &Scope<'_>,
        depth: usize,
    ) -> Result<IndexMap<String, Value>> {
        self.batch(requests, scope, depth).await
    }
}
