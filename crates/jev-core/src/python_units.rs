use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use futures_util::future::join_all;
use indexmap::{IndexMap, IndexSet};
use jev_sdk::Criteria;
use jev_sdk::signal::{AbortController, Signal};
use serde::Serialize;
use serde_json::{Value, json};

use crate::decisions::Decisions;
use crate::pattern::Pattern;
use crate::python_nodes::{
    Builder, Scope, Symbol, SymbolKind, Vocab, arg, function_def, name, node,
};
use crate::python_search::{Candidate, SearchHooks, search_unit};
use crate::run_context::{
    CachedUnit, DecisionKind, DecisionPathEntry, Layout, LineSlot, PythonNode, RunContext,
    SEPARATOR, UnitCacheEntry, attempt_scope,
};
use crate::types::{Error, Result, num};

pub const ENTRY: &str = "main";
const SNIPPET_CHARS: usize = 1200;
const REASON_CHARS: usize = 600;
const SEARCH_DROPPED: &str = "every search candidate was dropped";

static FRAME: Pattern = Pattern::new(r#"^\s*File "([^"]+)", line ([0-9]+)(?:, in .*)?\s*$"#);
static SHORT_FRAME: Pattern = Pattern::new(r"^\s*([^\s:]+\.py):([0-9]+)(?::\s|\s)");
static INDENTED: Pattern = Pattern::new(r"^\s+\S");
static PY_PATH: Pattern = Pattern::new(r"[A-Za-z0-9_./-]+\.py\b");
static IDENTIFIER: Pattern = Pattern::new(r"^[A-Za-z_][A-Za-z0-9_]*$");
static NUMBER: Pattern = Pattern::new(r"^-?[0-9]+(?:\.[0-9]+)?$");

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Peer {
    pub name: String,
    pub arity: u64,
    pub purpose: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Unit {
    pub name: String,
    pub arity: u64,
    pub purpose: String,
    pub module: Option<String>,
    pub params: Vec<String>,
    pub body: Vec<PythonNode>,
}

impl Unit {
    #[must_use]
    pub fn peer(&self) -> Peer {
        Peer {
            name: self.name.clone(),
            arity: self.arity,
            purpose: self.purpose.clone(),
            module: self.module.clone(),
        }
    }

    #[must_use]
    pub fn def(&self) -> PythonNode {
        self.def_with(self.body.clone())
    }

    #[must_use]
    pub fn def_with(&self, body: Vec<PythonNode>) -> PythonNode {
        function_def(
            &self.name,
            self.params.iter().map(|param| arg(param)).collect(),
            body,
        )
    }

    #[must_use]
    pub fn is_entry(&self) -> bool {
        is_entry(self.module.as_deref())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum WaveQuestion {
    Identifier {
        values: Vec<String>,
        exclude: Vec<String>,
    },
    Terminal {
        values: Vec<Value>,
    },
    Production {
        criteria: Criteria,
    },
}

pub trait WaveBuilder: Builder {
    fn wave(
        &self,
        requests: IndexMap<String, WaveQuestion>,
        scope: &Scope<'_>,
        depth: usize,
    ) -> impl Future<Output = Result<IndexMap<String, Value>>> + Send;
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct UnitRepair {
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

pub trait UnitHooks: Sync {
    type Builder: Builder + Send;

    fn builder(
        &self,
        unit: &Unit,
        fork: Decisions,
        candidate: Option<usize>,
        repair: Option<UnitRepair>,
    ) -> Result<Self::Builder>;
    fn parent(&self, unit: &Unit) -> Scope<'_>;
    fn width(&self) -> usize {
        1
    }
    fn render(
        &self,
        unit: &Unit,
        body: &[PythonNode],
    ) -> impl Future<Output = Result<String>> + Send;
    fn check(
        &self,
        unit: &Unit,
        source: &str,
    ) -> impl Future<Output = Result<Option<UnitRepair>>> + Send;
    fn score(
        &self,
        unit: &Unit,
        decisions: &Decisions,
        source: &str,
        candidate: usize,
    ) -> impl Future<Output = Result<f64>> + Send;
    fn report(&self, unit: &Unit, candidate: &Candidate)
    -> impl Future<Output = Result<()>> + Send;
    fn started(&self, _unit: &Unit) -> Result<()> {
        Ok(())
    }

    fn validated(&self, _unit: &Unit, _candidate: Option<usize>) -> Result<()> {
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailureAttribution {
    pub target: String,
    pub path: String,
    pub field: String,
    pub scope: Option<String>,
    pub unit: Option<String>,
    pub line: Option<u64>,
    pub decision_id: Option<u64>,
    pub chosen: Option<String>,
    pub forced: Vec<String>,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceFrame {
    pub path: String,
    pub line: u64,
    pub source: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UnitAttempt {
    pub scope: Option<String>,
    pub entries: Vec<DecisionPathEntry>,
}

fn import_from(module: &str, id: &str) -> PythonNode {
    node(
        "ImportFrom",
        json!({ "module": module, "names": [node("alias", json!({ "name": id, "asname": null }))], "level": 0 }),
    )
}

fn is_import(statement: &PythonNode) -> bool {
    matches!(
        statement.get("_type").and_then(Value::as_str),
        Some("Import" | "ImportFrom")
    )
}

fn counts(n: u64, describe: impl Fn(u64) -> String) -> Criteria {
    (0..=n).map(|i| (i.to_string(), describe(i))).collect()
}

fn plural(n: u64) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn count_of(text: &str) -> Result<u64> {
    text.parse()
        .map_err(|_| Error::failed(format!("Expected a count, got {text}.")))
}

fn wave_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(value) => value.to_string(),
        None => String::new(),
    }
}

fn prefix(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

pub async fn decompose_layout(root: &impl Builder, scope: &Scope<'_>) -> Result<Layout> {
    let pkg = root
        .identifier("package_name", scope, &[ENTRY.to_owned()])
        .await?;
    let criteria = (1..=3)
        .map(|n| {
            (
                n.to_string(),
                format!("{n} module{} inside the package {pkg}.", plural(n)),
            )
        })
        .collect();
    let count = count_of(&root.pick("module_count", scope, criteria).await?)?;
    let mut modules = Vec::new();
    for i in 0..count {
        let exclude: Vec<String> = std::iter::once(pkg.clone())
            .chain(modules.iter().cloned())
            .collect();
        modules.push(
            root.identifier(&format!("module_{i}_name"), scope, &exclude)
                .await?,
        );
    }
    Ok(Layout { pkg, modules })
}

pub async fn decompose(
    root: &impl WaveBuilder,
    scope: &Scope<'_>,
    vocab: &Vocab,
    peers: &mut Vec<Peer>,
    layout: Option<&Layout>,
) -> Result<Vec<Unit>> {
    if vocab.purposes.is_empty() {
        return Ok(Vec::new());
    }
    let unit_count = counts(6, |i| {
        if i == 0 {
            "No helper functions; write the program as one main block.".to_owned()
        } else {
            format!(
                "{i} helper function{}, each generated on its own, then a main block that uses them.",
                plural(i)
            )
        }
    });
    let count = count_of(&root.pick("unit_count", scope, unit_count).await?)?;
    let mut units: Vec<Unit> = Vec::new();
    for i in 0..count {
        let (name_key, arity_key, purpose_key) = (
            format!("unit_{i}_name"),
            format!("unit_{i}_arity"),
            format!("unit_{i}_purpose"),
        );
        let requests = IndexMap::from([
            (
                name_key.clone(),
                WaveQuestion::Identifier {
                    values: vocab.identifiers.clone(),
                    exclude: units.iter().map(|unit| unit.name.clone()).collect(),
                },
            ),
            (
                arity_key.clone(),
                WaveQuestion::Production {
                    criteria: counts(3, |n| format!("{n} positional parameter{}.", plural(n))),
                },
            ),
            (
                purpose_key.clone(),
                WaveQuestion::Terminal {
                    values: vocab.purposes.iter().cloned().map(Value::from).collect(),
                },
            ),
        ]);
        let spec = root.wave(requests, scope, 0).await?;
        let name = wave_text(spec.get(&name_key));
        let arity = count_of(&wave_text(spec.get(&arity_key)))?;
        let purpose = wave_text(spec.get(&purpose_key));

        let mut unit_scope = scope.child(true, false);
        let mut params: Vec<String> = Vec::new();
        for j in 0..arity {
            let param = root
                .identifier(&format!("unit_{i}_parameter_{j}"), &unit_scope, &params)
                .await?;
            unit_scope
                .names
                .insert(param.clone(), Symbol::of(SymbolKind::Parameter));
            params.push(param);
        }

        let module = match layout {
            Some(layout) => {
                let mut criteria =
                    Criteria::from([(ENTRY.to_owned(), format!("The entry script {ENTRY}.py."))]);
                for (k, module) in layout.modules.iter().enumerate() {
                    criteria.insert(
                        format!("module_{k}"),
                        format!("Package module {}/{module}.py.", layout.pkg),
                    );
                }
                let picked = root
                    .pick(&format!("unit_{i}_module"), scope, criteria)
                    .await?;
                if picked == ENTRY {
                    Some(ENTRY.to_owned())
                } else {
                    let index: usize = picked
                        .strip_prefix("module_")
                        .and_then(|index| index.parse().ok())
                        .unwrap_or_default();
                    let module = layout
                        .modules
                        .get(index)
                        .ok_or_else(|| Error::failed(format!("Unknown module choice {picked}.")))?;
                    Some(format!("{}.{module}", layout.pkg))
                }
            }
            None => None,
        };

        let unit = Unit {
            name,
            arity,
            purpose,
            module,
            params,
            body: Vec::new(),
        };
        peers.push(unit.peer());
        units.push(unit);
    }
    Ok(units)
}

#[must_use]
pub fn is_entry(module: Option<&str>) -> bool {
    module.is_none_or(|module| module == ENTRY)
}

#[must_use]
pub fn peers_of(module: Option<&str>, all: &[Peer]) -> Vec<Peer> {
    if is_entry(module) {
        return all.to_vec();
    }
    all.iter()
        .filter(|peer| !is_entry(peer.module.as_deref()))
        .cloned()
        .collect()
}

#[must_use]
pub fn normalize_unit_task(objective: &str) -> String {
    objective.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[must_use]
pub fn cached_peer(unit: &CachedUnit) -> Peer {
    Peer {
        name: unit.name.clone(),
        arity: unit.arity,
        purpose: unit.purpose.clone(),
        module: unit.module.clone(),
    }
}

#[must_use]
pub fn unit_from_cached(cached: &CachedUnit) -> Unit {
    Unit {
        name: cached.name.clone(),
        arity: cached.arity,
        purpose: cached.purpose.clone(),
        module: cached.module.clone(),
        params: cached.params.clone(),
        body: cached.body.clone().unwrap_or_default(),
    }
}

#[must_use]
pub fn unit_to_cached(unit: &Unit, validated: bool) -> CachedUnit {
    CachedUnit {
        name: unit.name.clone(),
        arity: unit.arity,
        purpose: unit.purpose.clone(),
        params: unit.params.clone(),
        module: unit.module.clone(),
        body: validated.then(|| unit.body.clone()),
    }
}

pub fn load_unit_cache(
    context: &RunContext,
    target: &str,
    task: &str,
) -> Result<Option<UnitCacheEntry>> {
    let Some(stored) = context.units(target)? else {
        return Ok(None);
    };
    if stored.task != task {
        context.set_units(target, None)?;
        return Ok(None);
    }
    Ok(Some(stored))
}

pub fn save_unit_cache(context: &RunContext, target: &str, entry: UnitCacheEntry) -> Result<()> {
    context.set_units(target, Some(entry))
}

pub fn drop_unit_cache(context: &RunContext, target: &str) -> Result<()> {
    context.set_units(target, None)
}

pub fn invalidate_cached_bodies(
    context: &RunContext,
    target: &str,
    names: Option<&[String]>,
) -> Result<Vec<String>> {
    let Some(mut entry) = context.units(target)? else {
        return Ok(Vec::new());
    };
    let mut affected = Vec::new();
    for unit in &mut entry.units {
        if names.is_some_and(|names| !names.contains(&unit.name)) || unit.body.is_none() {
            continue;
        }
        unit.body = None;
        affected.push(unit.name.clone());
    }
    context.set_units(target, Some(entry))?;
    Ok(affected)
}

fn unit_scope<'p>(unit: &Unit, parent: &'p Scope<'p>) -> Scope<'p> {
    Scope {
        names: unit
            .params
            .iter()
            .map(|param| (param.clone(), Symbol::of(SymbolKind::Parameter)))
            .collect(),
        parent: Some(parent),
        function: true,
        looping: false,
    }
}

async fn generate_body<H: UnitHooks>(
    unit: &Unit,
    hooks: &H,
    fork: Decisions,
    candidate: Option<usize>,
    repair: Option<UnitRepair>,
) -> Result<Vec<PythonNode>> {
    let parent = hooks.parent(unit);
    let scope = unit_scope(unit, &parent);
    let mut body = Vec::new();
    hooks
        .builder(unit, fork, candidate, repair)?
        .block(&mut body, &scope, 1, "function_body")
        .await?;
    Ok(body)
}

struct UnitSearch<'a, H> {
    unit: &'a Unit,
    hooks: &'a H,
}

impl<H: UnitHooks> SearchHooks for UnitSearch<'_, H> {
    fn width(&self) -> usize {
        self.hooks.width()
    }

    async fn generate(&self, fork: Decisions, candidate: usize) -> Result<Vec<PythonNode>> {
        generate_body(self.unit, self.hooks, fork, Some(candidate), None).await
    }

    async fn render(&self, body: &[PythonNode]) -> Result<String> {
        self.hooks.render(self.unit, body).await
    }

    async fn check(&self, source: &str) -> Result<Option<String>> {
        Ok(self
            .hooks
            .check(self.unit, source)
            .await?
            .map(|repair| repair.reason))
    }

    async fn score(&self, decisions: &Decisions, source: &str, candidate: usize) -> Result<f64> {
        self.hooks
            .score(self.unit, decisions, source, candidate)
            .await
    }

    async fn report(&self, candidate: &Candidate) -> Result<()> {
        self.hooks.report(self.unit, candidate).await
    }
}

async fn search_fill<H: UnitHooks>(
    unit: &mut Unit,
    decisions: &Decisions,
    hooks: &H,
    signal: &Signal,
) -> Result<()> {
    let search = UnitSearch {
        unit: &*unit,
        hooks,
    };
    match search_unit(&unit.name, &decisions.fork(signal), &search).await {
        Ok(candidates) => {
            let kept = candidates.into_iter().find(|candidate| candidate.kept);
            let index = kept.as_ref().map(|candidate| candidate.index);
            if let Some(kept) = kept {
                unit.body = kept.body;
            }
            hooks.validated(unit, index)?;
            Ok(())
        }
        Err(error) if error.message().contains(SEARCH_DROPPED) => {
            let repair = UnitRepair {
                reason: "search".to_owned(),
                symbol: None,
                snippet: Some(prefix(error.message(), SNIPPET_CHARS)),
            };
            unit.body =
                generate_body(unit, hooks, decisions.fork(signal), None, Some(repair)).await?;
            let source = hooks.render(unit, &unit.body).await?;
            if hooks.check(unit, &source).await?.is_some() {
                return Err(error);
            }
            hooks.validated(unit, None)?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

async fn fill_unit<H: UnitHooks>(
    unit: &mut Unit,
    decisions: &Decisions,
    hooks: &H,
    signal: &Signal,
) -> Result<()> {
    hooks.started(unit)?;
    if hooks.width() > 1 {
        return search_fill(unit, decisions, hooks, signal).await;
    }
    unit.body = generate_body(unit, hooks, decisions.fork(signal), None, None).await?;
    let source = hooks.render(unit, &unit.body).await?;
    let Some(first) = hooks.check(unit, &source).await? else {
        hooks.validated(unit, None)?;
        return Ok(());
    };
    unit.body.clear();
    let repair = UnitRepair {
        reason: first.reason.clone(),
        symbol: first.symbol.clone(),
        snippet: (first.reason == "compile").then(|| prefix(&source, SNIPPET_CHARS)),
    };
    unit.body = generate_body(unit, hooks, decisions.fork(signal), None, Some(repair)).await?;
    let source = hooks.render(unit, &unit.body).await?;
    if let Some(second) = hooks.check(unit, &source).await? {
        return Err(Error::failed(format!(
            "Unit {}: static check failed twice ({} then {}); the write is aborted.",
            unit.name, first.reason, second.reason
        )));
    }
    hooks.validated(unit, None)?;
    Ok(())
}

pub async fn fill_units(
    units: &mut [Unit],
    decisions: &Decisions,
    hooks: &impl UnitHooks,
) -> Result<()> {
    let controller = AbortController::new();
    let signal = controller.signal();
    let first_error: OnceLock<Error> = OnceLock::new();
    let outcomes = join_all(units.iter_mut().map(|unit| {
        let (controller, signal, first_error) = (&controller, &signal, &first_error);
        async move {
            let outcome = fill_unit(unit, decisions, hooks, signal).await;
            if let Err(error) = &outcome {
                let _ = first_error.set(error.clone());
                controller.abort(error.message());
            }
            outcome
        }
    }))
    .await;
    for outcome in outcomes {
        outcome.map_err(|error| first_error.get().cloned().unwrap_or(error))?;
    }
    Ok(())
}

#[must_use]
pub fn assemble(main: &[PythonNode], units: &[Unit]) -> Vec<PythonNode> {
    main.iter()
        .filter(|statement| is_import(statement))
        .cloned()
        .chain(units.iter().map(Unit::def))
        .chain(
            main.iter()
                .filter(|statement| !is_import(statement))
                .cloned(),
        )
        .collect()
}

fn called_units<'u>(value: &Value, by_name: &HashMap<&str, &'u Unit>, out: &mut BTreeSet<&'u str>) {
    match value {
        Value::Array(items) => {
            for item in items {
                called_units(item, by_name, out);
            }
        }
        Value::Object(fields) => {
            if fields.get("_type").and_then(Value::as_str) == Some("Call")
                && let Some(func) = fields.get("func")
                && func.get("_type").and_then(Value::as_str) == Some("Name")
                && let Some(unit) = func
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| by_name.get(id))
            {
                out.insert(unit.name.as_str());
            }
            for (key, child) in fields {
                if key != "_type" {
                    called_units(child, by_name, out);
                }
            }
        }
        _ => {}
    }
}

fn calls_in<'u>(body: &[PythonNode], by_name: &HashMap<&str, &'u Unit>) -> BTreeSet<&'u str> {
    let mut out = BTreeSet::new();
    for statement in body {
        called_units(statement, by_name, &mut out);
    }
    out
}

fn by_name(units: &[Unit]) -> HashMap<&str, &Unit> {
    units
        .iter()
        .map(|unit| (unit.name.as_str(), unit))
        .collect()
}

#[must_use]
pub fn dependent_names(unit: &Unit, units: &[Unit]) -> Vec<String> {
    let by_name = by_name(units);
    let mut names: BTreeSet<&str> = calls_in(&unit.body, &by_name)
        .into_iter()
        .filter(|callee| *callee != unit.name)
        .collect();
    for other in units {
        if other.name != unit.name && calls_in(&other.body, &by_name).contains(unit.name.as_str()) {
            names.insert(other.name.as_str());
        }
    }
    names.into_iter().map(str::to_owned).collect()
}

pub fn commit_repaired_unit(
    context: &RunContext,
    target: &str,
    repaired: &Unit,
    units: &[Unit],
) -> Result<Vec<String>> {
    let Some(mut entry) = context.units(target)? else {
        return Ok(Vec::new());
    };
    if let Some(cached) = entry
        .units
        .iter_mut()
        .find(|cached| cached.name == repaired.name)
    {
        cached.body = Some(repaired.body.clone());
    }
    let present: HashSet<String> = entry
        .units
        .iter()
        .map(|cached| cached.name.clone())
        .collect();
    let dependents: Vec<String> = dependent_names(repaired, units)
        .into_iter()
        .filter(|name| present.contains(name))
        .collect();
    context.set_units(target, Some(entry))?;
    invalidate_cached_bodies(context, target, Some(&dependents))?;
    Ok(dependents)
}

fn cross_imports(
    from: &str,
    statements: &[PythonNode],
    units: &HashMap<&str, &Unit>,
) -> Vec<PythonNode> {
    let mut called: Vec<&Unit> = calls_in(statements, units)
        .into_iter()
        .filter_map(|name| units.get(name).copied())
        .filter(|unit| unit.module.as_deref() != Some(from))
        .collect();
    called.sort_by(|a, b| a.module.cmp(&b.module).then_with(|| a.name.cmp(&b.name)));
    called
        .into_iter()
        .map(|unit| import_from(unit.module.as_deref().unwrap_or_default(), &unit.name))
        .collect()
}

#[must_use]
pub fn assemble_project(
    main: &[PythonNode],
    units: &[Unit],
    layout: &Layout,
) -> IndexMap<String, PythonNode> {
    let by_name = by_name(units);
    let def_of = |unit: &Unit| {
        let mut body = cross_imports(
            unit.module.as_deref().unwrap_or_default(),
            &unit.body,
            &by_name,
        );
        body.extend(unit.body.iter().cloned());
        unit.def_with(body)
    };
    let module =
        |body: Vec<PythonNode>| node("Module", json!({ "body": body, "type_ignores": [] }));
    let statements: Vec<PythonNode> = main
        .iter()
        .filter(|statement| !is_import(statement))
        .cloned()
        .collect();
    let test = node(
        "Compare",
        json!({ "left": name("__name__", false), "ops": [node("Eq", json!({}))], "comparators": [node("Constant", json!({ "value": "__main__", "kind": null }))] }),
    );
    let guard_body = if statements.is_empty() {
        vec![node("Pass", json!({}))]
    } else {
        statements.clone()
    };
    let guard = node(
        "If",
        json!({ "test": test, "body": guard_body, "orelse": [] }),
    );
    let mut entry: Vec<PythonNode> = main
        .iter()
        .filter(|statement| is_import(statement))
        .cloned()
        .collect();
    entry.extend(cross_imports(ENTRY, &statements, &by_name));
    entry.extend(
        units
            .iter()
            .filter(|unit| unit.module.as_deref() == Some(ENTRY))
            .map(def_of),
    );
    entry.push(guard);

    let mut files = IndexMap::from([(format!("{}/__init__.py", layout.pkg), module(Vec::new()))]);
    for name in &layout.modules {
        let qualified = format!("{}.{name}", layout.pkg);
        let defs: Vec<PythonNode> = units
            .iter()
            .filter(|unit| unit.module.as_deref() == Some(qualified.as_str()))
            .map(def_of)
            .collect();
        if !defs.is_empty() {
            files.insert(format!("{}/{name}.py", layout.pkg), module(defs));
        }
    }
    files.insert(format!("{ENTRY}.py"), module(entry));
    files
}

#[must_use]
pub fn parse_traceback(text: &str) -> Vec<TraceFrame> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut frames = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let captures = FRAME
            .captures(line)
            .into_iter()
            .next()
            .or_else(|| SHORT_FRAME.captures(line).into_iter().next());
        let Some(captures) = captures else {
            continue;
        };
        let path = captures.get(1).map_or("", |found| found.as_str());
        let Some(number) = captures
            .get(2)
            .and_then(|found| found.as_str().parse::<u64>().ok())
        else {
            continue;
        };
        if path.starts_with('<') {
            continue;
        }
        let source = lines
            .get(i + 1)
            .filter(|next| !FRAME.is_match(next) && INDENTED.is_match(next))
            .map(|next| next.trim().to_owned());
        frames.push(TraceFrame {
            path: path.to_owned(),
            line: number,
            source,
        });
    }
    frames
}

#[must_use]
pub fn decoded_answer(answer: &str) -> String {
    match serde_json::from_str::<Value>(answer) {
        Ok(Value::Null) => "None".to_owned(),
        Ok(Value::String(text)) => text,
        Ok(Value::Bool(flag)) => flag.to_string(),
        Ok(Value::Number(number)) => number
            .as_f64()
            .map_or_else(|| number.to_string(), |value| num(value).to_string()),
        _ => answer.to_owned(),
    }
}

fn word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

#[must_use]
pub fn answer_appears(text: &str, answer: &str) -> bool {
    if answer.is_empty() {
        return false;
    }
    if !IDENTIFIER.is_match(answer) && !NUMBER.is_match(answer) {
        return text.contains(answer);
    }
    let mut start = 0;
    while let Some(found) = text[start..].find(answer) {
        let at = start + found;
        let before = text[..at].chars().next_back();
        let after = text[at + answer.len()..].chars().next();
        if !before.is_some_and(word_char) && !after.is_some_and(word_char) {
            return true;
        }
        start = at + 1;
    }
    false
}

#[must_use]
pub fn forced_labels(entry: &DecisionPathEntry) -> Vec<String> {
    let others: Vec<String> = entry
        .alternatives
        .iter()
        .filter(|alternative| alternative.label != entry.chosen)
        .map(|alternative| alternative.label.clone())
        .collect();
    if others.is_empty() {
        entry
            .alternatives
            .iter()
            .map(|alternative| alternative.label.clone())
            .collect()
    } else {
        others
    }
}

fn failing_leaf<'e>(
    entries: &'e [DecisionPathEntry],
    evidence: &str,
) -> Option<&'e DecisionPathEntry> {
    let leaves: Vec<&DecisionPathEntry> = entries
        .iter()
        .filter(|entry| entry.kind == DecisionKind::Leaf)
        .collect();
    leaves
        .iter()
        .rev()
        .find(|entry| {
            entry
                .answer
                .as_deref()
                .is_some_and(|answer| answer_appears(evidence, &decoded_answer(answer)))
        })
        .or_else(|| leaves.last())
        .copied()
}

fn field_of(slot: &LineSlot) -> String {
    slot.field.clone().unwrap_or_else(|| {
        slot.scope.as_deref().map_or_else(
            || "content".to_owned(),
            |scope| scope.split(SEPARATOR).next().unwrap_or_default().to_owned(),
        )
    })
}

pub fn unit_attempt_path(
    context: &RunContext,
    field: &str,
    unit: &str,
    scope: Option<&str>,
    target: Option<&str>,
) -> Result<UnitAttempt> {
    let attempt_at = |scope: String| -> Result<Option<UnitAttempt>> {
        let entries = context.path_for(&scope)?;
        Ok((!entries.is_empty()).then(|| UnitAttempt {
            scope: Some(scope),
            entries,
        }))
    };
    if let Some(scope) = scope
        && let Some(recorded) = attempt_at(scope.to_owned())?
    {
        return Ok(recorded);
    }
    let unit_target = target.unwrap_or(field);
    if let Some(kept) = context.kept_candidate(unit_target, unit)?
        && let Some(attempt) = attempt_at(attempt_scope(
            field,
            Some(unit),
            Some(kept),
            Some(unit_target),
        ))?
    {
        return Ok(attempt);
    }
    for candidate in 0..8 {
        if let Some(attempt) = attempt_at(attempt_scope(
            field,
            Some(unit),
            Some(candidate),
            Some(unit_target),
        ))? {
            return Ok(attempt);
        }
    }
    Ok(UnitAttempt::default())
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn resolve_key(keys: &[String], workspace: &str, path: &str) -> Option<String> {
    let normalized = path.replace('\\', "/");
    let mut candidates = vec![
        path.to_owned(),
        normalized.clone(),
        basename(&normalized).to_owned(),
    ];
    if normalized.starts_with('/')
        && let Ok(relative) = Path::new(&normalized).strip_prefix(workspace)
    {
        candidates.push(relative.to_string_lossy().replace('\\', "/"));
    }
    if let Some(found) = candidates
        .into_iter()
        .find(|candidate| !candidate.is_empty() && keys.contains(candidate))
    {
        return Some(found);
    }
    let wanted = basename(&normalized);
    let matches: Vec<&String> = keys.iter().filter(|key| basename(key) == wanted).collect();
    match matches.as_slice() {
        [only] => Some((*only).clone()),
        _ => None,
    }
}

fn text_attribution(
    context: &RunContext,
    keys: &[String],
    workspace: &str,
    text: &str,
    reason: String,
) -> Result<Option<FailureAttribution>> {
    let mentioned: IndexSet<String> = PY_PATH
        .find_all(text)
        .into_iter()
        .filter_map(|path| resolve_key(keys, workspace, path))
        .collect();
    let searched: Vec<String> = if mentioned.is_empty() {
        keys.to_vec()
    } else {
        mentioned.into_iter().collect()
    };
    let mut best: Option<(String, LineSlot, DecisionPathEntry, usize)> = None;
    for key in searched {
        let Some(map) = context.lines_for(&key)? else {
            continue;
        };
        let scopes: IndexSet<&str> = map
            .values()
            .filter_map(|slot| slot.scope.as_deref())
            .collect();
        for scope in scopes {
            for entry in context.path_for(scope)? {
                let Some(answer) = entry
                    .answer
                    .as_deref()
                    .filter(|_| entry.kind == DecisionKind::Leaf)
                else {
                    continue;
                };
                let answer = decoded_answer(answer);
                let length = answer.chars().count();
                if length < 2 || !answer_appears(text, &answer) {
                    continue;
                }
                if best.as_ref().is_none_or(|(.., score)| length > *score)
                    && let Some(slot) = map
                        .values()
                        .find(|slot| slot.scope.as_deref() == Some(scope))
                {
                    best = Some((key.clone(), slot.clone(), entry, length));
                }
            }
        }
    }
    Ok(best.map(|(key, slot, entry, _)| FailureAttribution {
        target: slot.target.clone().unwrap_or_else(|| key.clone()),
        path: key,
        field: field_of(&slot),
        scope: slot.scope.clone(),
        unit: slot.unit.clone(),
        line: None,
        decision_id: Some(entry.decision_id),
        forced: forced_labels(&entry),
        chosen: Some(entry.chosen),
        reason,
    }))
}

pub fn attribute_failure(
    context: &RunContext,
    text: &str,
    workspace: &str,
) -> Result<Option<FailureAttribution>> {
    let reason = prefix(text.trim(), REASON_CHARS);
    let keys = context.line_paths()?;
    let mut mapped = Vec::new();
    for frame in parse_traceback(text) {
        let Some(key) = resolve_key(&keys, workspace, &frame.path) else {
            continue;
        };
        if let Some(slot) = context.slot_at_line(&key, frame.line)? {
            mapped.push((frame, key, slot));
        }
    }
    let chosen = mapped
        .iter()
        .rev()
        .find(|(.., slot)| slot.unit.is_some())
        .or_else(|| mapped.last());
    let Some((frame, key, slot)) = chosen else {
        return text_attribution(context, &keys, workspace, text, reason);
    };
    let field = field_of(slot);
    let attempt = match slot.unit.as_deref() {
        Some(unit) => unit_attempt_path(
            context,
            &field,
            unit,
            slot.scope.as_deref(),
            slot.target.as_deref(),
        )?,
        None => UnitAttempt {
            scope: slot.scope.clone(),
            entries: match slot.scope.as_deref() {
                Some(scope) => context.path_for(scope)?,
                None => Vec::new(),
            },
        },
    };
    let leaf = failing_leaf(&attempt.entries, frame.source.as_deref().unwrap_or(text));
    Ok(Some(FailureAttribution {
        target: slot.target.clone().unwrap_or_else(|| key.clone()),
        path: key.clone(),
        field,
        scope: attempt.scope,
        unit: slot.unit.clone(),
        line: Some(frame.line),
        decision_id: leaf.map(|leaf| leaf.decision_id),
        chosen: leaf.map(|leaf| leaf.chosen.clone()),
        forced: leaf.map(forced_labels).unwrap_or_default(),
        reason,
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use jev_sdk::DecisionAlternative;
    use jev_sdk::testing::ScriptedProvider;

    use super::*;
    use crate::types::DecisionIdentity;

    fn decisions() -> Decisions {
        Decisions::new(
            ScriptedProvider::new(Vec::new()),
            10,
            &Signal::never(),
            4,
            RunContext::new(),
            None,
        )
    }

    fn stub(name: &str, body: Vec<PythonNode>) -> Unit {
        Unit {
            name: name.to_owned(),
            arity: 0,
            purpose: name.to_owned(),
            module: None,
            params: Vec::new(),
            body,
        }
    }

    fn call(id: &str) -> Vec<PythonNode> {
        vec![node(
            "Expr",
            json!({ "value": node("Call", json!({ "func": name(id, false), "args": [], "keywords": [] })) }),
        )]
    }

    struct FakeBuilder {
        unit: String,
        fork: Decisions,
        fatal: bool,
        aborted: Arc<Mutex<Vec<String>>>,
    }

    impl Builder for FakeBuilder {
        async fn pick(
            &self,
            slot: &str,
            _scope: &Scope<'_>,
            _criteria: Criteria,
        ) -> Result<String> {
            Err(Error::failed(format!("unexpected pick {slot}")))
        }

        async fn identifier(
            &self,
            slot: &str,
            _scope: &Scope<'_>,
            _exclude: &[String],
        ) -> Result<String> {
            Err(Error::failed(format!("unexpected identifier {slot}")))
        }

        async fn block(
            &self,
            _body: &mut Vec<PythonNode>,
            _scope: &Scope<'_>,
            _depth: usize,
            _slot: &str,
        ) -> Result<()> {
            if self.fatal {
                return Err(Error::failed("provider exploded"));
            }
            if self.unit == "shout" {
                self.fork.signal().cancelled().await;
                self.aborted.lock().unwrap().push(self.unit.clone());
            }
            Ok(())
        }
    }

    #[derive(Default)]
    struct Fake {
        fatal: bool,
        source: String,
        verdicts: Mutex<Vec<Option<UnitRepair>>>,
        checks: Mutex<Vec<String>>,
        repairs: Mutex<Vec<Option<UnitRepair>>>,
        aborted: Arc<Mutex<Vec<String>>>,
    }

    impl UnitHooks for Fake {
        type Builder = FakeBuilder;

        fn builder(
            &self,
            unit: &Unit,
            fork: Decisions,
            _candidate: Option<usize>,
            repair: Option<UnitRepair>,
        ) -> Result<FakeBuilder> {
            self.repairs.lock().unwrap().push(repair);
            Ok(FakeBuilder {
                unit: unit.name.clone(),
                fork,
                fatal: self.fatal,
                aborted: Arc::clone(&self.aborted),
            })
        }

        fn parent(&self, _unit: &Unit) -> Scope<'_> {
            Scope::default()
        }

        async fn render(&self, unit: &Unit, _body: &[PythonNode]) -> Result<String> {
            Ok(if self.source.is_empty() {
                format!("def {}():\n    pass\n", unit.name)
            } else {
                self.source.clone()
            })
        }

        async fn check(&self, unit: &Unit, _source: &str) -> Result<Option<UnitRepair>> {
            if unit.name == "shout" {
                return Ok(None);
            }
            self.checks.lock().unwrap().push(unit.name.clone());
            let mut verdicts = self.verdicts.lock().unwrap();
            Ok(if verdicts.is_empty() {
                None
            } else {
                verdicts.remove(0)
            })
        }

        async fn score(
            &self,
            _unit: &Unit,
            _decisions: &Decisions,
            _source: &str,
            _candidate: usize,
        ) -> Result<f64> {
            Ok(0.0)
        }

        async fn report(&self, _unit: &Unit, _candidate: &Candidate) -> Result<()> {
            Ok(())
        }
    }

    fn repair(reason: &str, symbol: Option<&str>) -> Option<UnitRepair> {
        Some(UnitRepair {
            reason: reason.to_owned(),
            symbol: symbol.map(str::to_owned),
            snippet: None,
        })
    }

    #[tokio::test]
    async fn a_unit_whose_static_check_fails_twice_aborts_the_other_in_flight_unit() {
        let hooks = Fake {
            verdicts: Mutex::new(vec![repair("return", None), repair("arity", Some("shout"))]),
            ..Fake::default()
        };
        let mut units = vec![stub("greet", Vec::new()), stub("shout", Vec::new())];
        let error = fill_units(&mut units, &decisions(), &hooks)
            .await
            .err()
            .unwrap();
        assert!(
            error
                .message()
                .contains("static check failed twice (return then arity)")
        );
        assert_eq!(hooks.checks.lock().unwrap().len(), 2);
        assert_eq!(*hooks.aborted.lock().unwrap(), vec!["shout".to_owned()]);
    }

    #[tokio::test]
    async fn a_fatal_generation_error_is_not_retried_by_the_static_check_path() {
        let hooks = Fake {
            fatal: true,
            ..Fake::default()
        };
        let mut units = vec![stub("solo", Vec::new())];
        let error = fill_units(&mut units, &decisions(), &hooks)
            .await
            .err()
            .unwrap();
        assert_eq!(error.message(), "provider exploded");
        assert!(hooks.checks.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_compile_failure_retries_with_the_source_snippet_and_the_reason() {
        let source = "def solo():\n    return (\n";
        let hooks = Fake {
            source: source.to_owned(),
            verdicts: Mutex::new(vec![repair("compile", None)]),
            ..Fake::default()
        };
        let mut units = vec![stub("solo", Vec::new())];
        fill_units(&mut units, &decisions(), &hooks).await.unwrap();
        let expected = UnitRepair {
            reason: "compile".to_owned(),
            symbol: None,
            snippet: Some(source.to_owned()),
        };
        assert_eq!(*hooks.repairs.lock().unwrap(), vec![None, Some(expected)]);
    }

    #[test]
    fn a_committed_repair_invalidates_the_units_that_call_or_are_called_by_it() {
        let context = RunContext::new();
        let units = vec![
            stub("caller", call("repaired")),
            stub("repaired", call("helper")),
            stub("helper", Vec::new()),
            stub("unrelated", Vec::new()),
        ];
        let entry = UnitCacheEntry {
            task: "task text".to_owned(),
            layout: None,
            units: units
                .iter()
                .map(|unit| unit_to_cached(unit, true))
                .collect(),
        };
        save_unit_cache(&context, "main.py", entry).unwrap();

        assert_eq!(dependent_names(&units[1], &units), ["caller", "helper"]);
        assert_eq!(
            commit_repaired_unit(&context, "main.py", &units[1], &units).unwrap(),
            ["caller", "helper"]
        );
        let entry = load_unit_cache(&context, "main.py", "task text")
            .unwrap()
            .unwrap();
        let body_of = |name: &str| {
            entry
                .units
                .iter()
                .find(|unit| unit.name == name)
                .unwrap()
                .body
                .clone()
        };
        assert!(body_of("repaired").is_some());
        assert!(body_of("caller").is_none());
        assert!(body_of("helper").is_none());
        assert!(body_of("unrelated").is_some());
        assert!(
            commit_repaired_unit(&context, "other.py", &units[1], &units)
                .unwrap()
                .is_empty()
        );
        assert!(
            load_unit_cache(&context, "main.py", "other task")
                .unwrap()
                .is_none()
        );
        assert!(context.units("main.py").unwrap().is_none());
    }

    #[test]
    fn task_normalization_collapses_whitespace() {
        assert_eq!(normalize_unit_task("  write\n a   tool \t"), "write a tool");
    }

    #[test]
    fn project_assembly_imports_peers_across_modules_and_guards_the_entry() {
        let layout = Layout {
            pkg: "app".to_owned(),
            modules: vec!["core".to_owned(), "empty".to_owned()],
        };
        let mut helper = stub("helper", Vec::new());
        helper.module = Some("app.core".to_owned());
        let mut runner = stub("runner", call("helper"));
        runner.module = Some(ENTRY.to_owned());
        let files = assemble_project(&call("runner"), &[helper, runner], &layout);
        assert_eq!(
            files.keys().collect::<Vec<_>>(),
            ["app/__init__.py", "app/core.py", "main.py"]
        );
        let entry = &files["main.py"]["body"];
        assert_eq!(entry[0]["_type"], "FunctionDef");
        assert_eq!(entry[0]["body"][0], import_from("app.core", "helper"));
        assert_eq!(entry[1]["_type"], "If");
        assert_eq!(entry[1]["body"], json!(call("runner")));
    }

    fn leaf(decision_id: u64, chosen: &str, answer: &str, labels: &[&str]) -> DecisionPathEntry {
        DecisionPathEntry {
            decision_id,
            question_key: "string".to_owned(),
            identity: DecisionIdentity::default(),
            chosen: chosen.to_owned(),
            alternatives: labels
                .iter()
                .map(|label| DecisionAlternative {
                    label: (*label).to_owned(),
                    probability: 0.5,
                })
                .collect(),
            near_tie: true,
            kind: DecisionKind::Leaf,
            answer: Some(answer.to_owned()),
            answers: None,
        }
    }

    fn recorded_context() -> RunContext {
        let context = RunContext::new();
        let scope = attempt_scope("content", Some("greet"), None, Some("main.py"));
        context
            .record_decision(
                &scope,
                leaf(1, "value_0", "\"greet\"", &["value_0", "value_1"]),
            )
            .unwrap();
        context
            .record_decision(&scope, leaf(2, "value_1", "\"x\"", &["value_1"]))
            .unwrap();
        context
            .record_line(
                "main.py",
                2,
                LineSlot {
                    slot: "function_body".to_owned(),
                    unit: Some("greet".to_owned()),
                    scope: Some(scope),
                    target: Some("main.py".to_owned()),
                    ..LineSlot::default()
                },
            )
            .unwrap();
        context
    }

    #[test]
    fn a_unit_body_traceback_maps_to_the_leaf_named_on_its_source_line() {
        let context = recorded_context();
        let text = "Traceback (most recent call last):\n  File \"/ws/main.py\", line 2, in greet\n    return 'greet' + 1\nTypeError: boom\n";
        let attribution = attribute_failure(&context, text, "/ws").unwrap().unwrap();
        assert_eq!(attribution.unit.as_deref(), Some("greet"));
        assert_eq!(attribution.path, "main.py");
        assert_eq!(attribution.line, Some(2));
        assert_eq!(attribution.decision_id, Some(1));
        assert_eq!(attribution.forced, ["value_1"]);
    }

    #[test]
    fn a_checker_reason_without_a_traceback_maps_to_the_leaf_by_its_answer_text() {
        let context = recorded_context();
        let attribution = attribute_failure(
            &context,
            "main.py printed 'greet' but expected 'hello'",
            "/ws",
        )
        .unwrap()
        .unwrap();
        assert_eq!(attribution.unit.as_deref(), Some("greet"));
        assert_eq!(attribution.line, None);
        assert_eq!(attribution.decision_id, Some(1));
        assert_eq!(attribution.forced, ["value_1"]);
    }

    #[test]
    fn unattributable_failure_text_returns_none() {
        let context = recorded_context();
        assert!(
            attribute_failure(&context, "command not found: frobnicate", "/ws")
                .unwrap()
                .is_none()
        );
        let other = "Traceback (most recent call last):\n  File \"other.py\", line 2, in <module>\n    boom\n";
        assert!(attribute_failure(&context, other, "/ws").unwrap().is_none());
    }

    #[test]
    fn answers_match_on_word_boundaries_and_decode_like_python_values() {
        assert!(answer_appears("x = greet(1)", "greet"));
        assert!(!answer_appears("x = greeting", "greet"));
        assert!(answer_appears("got 10 items", "10"));
        assert!(!answer_appears("got 100 items", "10"));
        assert_eq!(decoded_answer("null"), "None");
        assert_eq!(decoded_answer("1.0"), "1");
        assert_eq!(decoded_answer("\"hi\""), "hi");
        assert_eq!(decoded_answer("not json"), "not json");
    }
}
