use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::decisions::{Decisions, State};
use crate::generation::{GenerateOptions, TextUpdate};
use crate::grid;
use crate::python_ast::{self, CandidateSpec};
use crate::python_builder::{
    self, AstBuilder, BuilderInput, BuilderReplay, RenderHook, ReportHook, Shared, StepInfo,
};
use crate::python_nodes::{self, Builder, Scope, Symbol, SymbolKind};
use crate::python_search::{self, Candidate};
use crate::python_units::{self, FailureAttribution, Peer, Unit, UnitHooks, UnitRepair};
use crate::run_context::{
    self, DecisionKind, DecisionPathEntry, Layout, LineSlot, PythonNode, RunContext, UnitCacheEntry,
};
use crate::types::{AstProgress, Decoder, Error, RepairKind, Result, TextChange, TextProgress};

#[derive(Clone, Debug, Default)]
pub struct RepairReplay {
    pub unit: Option<String>,
    pub path: Vec<DecisionPathEntry>,
    pub force_id: Option<u64>,
    pub forced: Option<String>,
    pub module_path: Option<Vec<DecisionPathEntry>>,
    pub regenerate: bool,
}

#[derive(Clone, Debug)]
pub struct RepairOutcome {
    pub kind: RepairKind,
    pub decision_id: Option<u64>,
    pub forced: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RepairedPython {
    pub files: IndexMap<String, String>,
    pub outcome: RepairOutcome,
}

#[derive(Clone, Debug)]
pub struct PythonGeneration {
    pub files: IndexMap<String, String>,
    pub outcome: Option<RepairOutcome>,
}

fn module(body: Vec<PythonNode>) -> PythonNode {
    python_nodes::node("Module", json!({ "body": body, "type_ignores": [] }))
}

fn replay(input: &RepairReplay, path: Vec<DecisionPathEntry>, force: bool) -> BuilderReplay {
    BuilderReplay {
        path,
        force_id: force.then_some(input.force_id).flatten(),
        forced: force.then(|| input.forced.clone()).flatten(),
    }
}

async fn preview(context: &RunContext, tree: &PythonNode, decisions: &Decisions) -> Result<String> {
    python_ast::unparse_python(
        &python_ast::preview_tree(tree, ""),
        decisions.signal(),
        usize::MAX,
        context,
    )
    .await
}

fn record_lines(
    context: &RunContext,
    path: &str,
    target: &str,
    field: &str,
    source: &str,
    units: &[Unit],
) -> Result<()> {
    let mut active: Option<&Unit> = None;
    let mut lines = IndexMap::new();
    for (index, line) in source.split('\n').enumerate() {
        if !line.trim().is_empty() && !line.starts_with(char::is_whitespace) {
            active = units
                .iter()
                .find(|unit| line.starts_with(&format!("def {}(", unit.name)));
        }
        let unit = active.map(|unit| unit.name.clone());
        let candidate = match &unit {
            Some(unit) => context.kept_candidate(target, unit)?,
            None => None,
        };
        lines.insert(
            u64::try_from(index + 1).unwrap_or(u64::MAX),
            LineSlot {
                slot: if unit.is_some() {
                    "function_body"
                } else {
                    "module_body"
                }
                .to_owned(),
                scope: Some(run_context::attempt_scope(
                    field,
                    unit.as_deref(),
                    candidate,
                    Some(target),
                )),
                unit,
                candidate,
                target: Some(target.to_owned()),
                field: Some(field.to_owned()),
                ..LineSlot::default()
            },
        );
    }
    context.record_line_map(path, lines)?;
    context.record_source(path, source)
}

async fn progress(
    shared: &Shared,
    source: String,
    info: StepInfo,
    unit: Option<String>,
    candidate: Option<u64>,
) -> Result<()> {
    let step = shared.budget.load(Ordering::SeqCst);
    shared
        .options
        .emit(TextUpdate {
            field: shared.field.clone(),
            value: source.clone(),
            done: false,
            change: Some(TextChange::Replace {
                replace: source.clone(),
            }),
            progress: Some(TextProgress {
                decoder: Decoder::Ast,
                step: u64::try_from(step).unwrap_or(u64::MAX),
                cursor: grid::grid_cursor(&source),
                grid: None,
                bytes: None,
                ast: Some(AstProgress {
                    production: info.production,
                    slot: info.slot,
                    symbols: info.symbols,
                    unit,
                    candidate,
                    decision_id: info.decision_id,
                    ..AstProgress::default()
                }),
            }),
        })
        .await
}

fn root_input(
    shared: &Arc<Shared>,
    decisions: &Decisions,
    peers: Vec<Peer>,
    replay: Option<BuilderReplay>,
) -> BuilderInput {
    let render_context = shared
        .options
        .context
        .clone()
        .unwrap_or_else(|| decisions.run_context().clone());
    let report_shared = Arc::clone(shared);
    let render_decisions = decisions.clone();
    BuilderInput {
        decisions: decisions.clone(),
        peers,
        replay,
        render: Arc::new(move |body| {
            let context = render_context.clone();
            let decisions = render_decisions.clone();
            Box::pin(async move { preview(&context, &module(body), &decisions).await })
        }),
        report: Arc::new(move |preview, info| {
            let shared = Arc::clone(&report_shared);
            Box::pin(async move { progress(&shared, preview, info, None, None).await })
        }),
        unit: None,
        candidate: None,
        repair: None,
    }
}

struct Hooks {
    shared: Arc<Shared>,
    decisions: Decisions,
    context: RunContext,
    target: String,
    peers: Vec<Peer>,
    units: Vec<Unit>,
    drafts: Arc<Mutex<IndexMap<String, Vec<PythonNode>>>>,
    validated: Mutex<HashSet<String>>,
    root_names: IndexMap<String, Symbol>,
    package_names: IndexMap<String, Symbol>,
}

impl Hooks {
    fn shared_decisions(&self) -> &Decisions {
        &self.decisions
    }
    fn input(
        &self,
        unit: &Unit,
        decisions: Decisions,
        candidate: Option<usize>,
        repair: Option<UnitRepair>,
        replay: Option<BuilderReplay>,
    ) -> BuilderInput {
        let render_context = self.context.clone();
        let render_unit = unit.clone();
        let render_decisions = decisions.clone();
        let report_decisions = decisions.clone();
        let drafts = Arc::clone(&self.drafts);
        let render: RenderHook = Arc::new(move |body| {
            let context = render_context.clone();
            let tree = module(vec![render_unit.def_with(body.clone())]);
            let decisions = render_decisions.clone();
            drafts
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(render_unit.name.clone(), body);
            Box::pin(async move { preview(&context, &tree, &decisions).await })
        });
        let shared = Arc::clone(&self.shared);
        let report_context = self.context.clone();
        let report_units = self.units.clone();
        let drafts = Arc::clone(&self.drafts);
        let report_unit = unit.name.clone();
        let candidate = candidate.and_then(|candidate| u64::try_from(candidate).ok());
        let report: ReportHook = Arc::new(move |_preview, info| {
            let shared = Arc::clone(&shared);
            let context = report_context.clone();
            let units = {
                let bodies = drafts.lock().unwrap_or_else(PoisonError::into_inner);
                report_units
                    .iter()
                    .map(|unit| {
                        unit.def_with(
                            bodies
                                .get(&unit.name)
                                .cloned()
                                .unwrap_or_else(|| unit.body.clone()),
                        )
                    })
                    .collect()
            };
            let unit = report_unit.clone();
            let decisions = report_decisions.clone();
            Box::pin(async move {
                let source = preview(&context, &module(units), &decisions).await?;
                progress(&shared, source, info, Some(unit), candidate).await
            })
        });
        BuilderInput {
            decisions,
            unit: Some(unit.name.clone()),
            candidate,
            peers: python_units::peers_of(unit.module.as_deref(), &self.peers),
            repair,
            replay,
            render,
            report,
        }
    }

    fn spec(&self, unit: &Unit) -> CandidateSpec {
        CandidateSpec {
            name: unit.name.clone(),
            params: unit.params.clone(),
            peers: self
                .peers
                .iter()
                .map(|peer| (peer.name.clone(), peer.arity))
                .collect(),
            wants_return: python_search::wants_return(&unit.purpose),
        }
    }
}

impl UnitHooks for Hooks {
    type Builder = AstBuilder;

    fn builder(
        &self,
        unit: &Unit,
        fork: Decisions,
        candidate: Option<usize>,
        repair: Option<UnitRepair>,
    ) -> Result<AstBuilder> {
        python_builder::create_builder(
            Arc::clone(&self.shared),
            self.input(unit, fork, candidate, repair, None),
        )
    }

    fn parent(&self, unit: &Unit) -> Scope<'_> {
        Scope {
            names: if unit.is_entry() {
                self.root_names.clone()
            } else {
                self.package_names.clone()
            },
            ..Scope::default()
        }
    }

    fn width(&self) -> usize {
        self.shared.options.search_width.unwrap_or(1)
    }

    async fn render(&self, unit: &Unit, body: &[PythonNode]) -> Result<String> {
        python_ast::unparse_python(
            &module(vec![unit.def_with(body.to_vec())]),
            self.shared_decisions().signal(),
            self.shared.options.max_bytes,
            &self.context,
        )
        .await
    }

    async fn check(&self, unit: &Unit, source: &str) -> Result<Option<UnitRepair>> {
        python_ast::diagnose_candidate(
            source,
            &self.spec(unit),
            self.shared_decisions().signal(),
            &self.context,
        )
        .await
    }

    async fn score(
        &self,
        unit: &Unit,
        decisions: &Decisions,
        source: &str,
        candidate: usize,
    ) -> Result<f64> {
        let state = json!({
            "task": { "prompt": self.shared.objective },
            "generation": {
                "phase": "search", "slot": "candidate_score", "field": self.shared.field, "unit": unit.name, "candidate": candidate,
                "purpose": unit.purpose, "arity": unit.arity, "params": unit.params,
                "peers": self.peers, "candidateSource": source,
            },
        });
        let levels: Vec<String> = python_search::RUBRIC
            .iter()
            .map(|level| (*level).to_owned())
            .collect();
        Ok(decisions.score(state.as_object().ok_or_else(|| Error::failed("Invalid Python search state."))?, "Rate this candidate function body for the stated purpose, task and typed peer signatures. Judge only the supplied candidate source. Do not propose code.", &levels, None).await?.expected)
    }

    async fn report(&self, unit: &Unit, candidate: &Candidate) -> Result<()> {
        if candidate.reason.is_none() && !candidate.kept {
            self.context.retain_candidates(
                &self.target,
                &unit.name,
                std::slice::from_ref(&candidate.body),
            )?;
        }
        self.shared
            .options
            .emit(TextUpdate {
                field: self.shared.field.clone(),
                value: candidate.source.clone(),
                done: false,
                change: Some(TextChange::Replace {
                    replace: candidate.source.clone(),
                }),
                progress: Some(TextProgress {
                    decoder: Decoder::Search,
                    step: u64::try_from(self.shared.budget.load(Ordering::SeqCst))
                        .unwrap_or(u64::MAX),
                    cursor: grid::grid_cursor(&candidate.source),
                    grid: None,
                    bytes: None,
                    ast: Some(AstProgress {
                        production: "candidate".to_owned(),
                        slot: "function_body".to_owned(),
                        symbols: unit.params.clone(),
                        unit: Some(unit.name.clone()),
                        candidate: u64::try_from(candidate.index).ok(),
                        kept: Some(candidate.kept),
                        reason: candidate.reason.clone(),
                        ..AstProgress::default()
                    }),
                }),
            })
            .await
    }

    fn started(&self, unit: &Unit) -> Result<()> {
        self.context
            .invalidate_unit_attempts(&self.target, &unit.name)
    }

    fn validated(&self, unit: &Unit, candidate: Option<usize>) -> Result<()> {
        self.validated
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(unit.name.clone());
        self.drafts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(unit.name.clone(), unit.body.clone());
        if let Some(candidate) = candidate.and_then(|candidate| u64::try_from(candidate).ok()) {
            self.context
                .record_kept_candidate(&self.target, &unit.name, candidate)?;
        }
        Ok(())
    }
}

fn module_entries(
    context: &RunContext,
    field: &str,
    target: &str,
) -> Result<Vec<DecisionPathEntry>> {
    Ok(context
        .path_for(&run_context::attempt_scope(field, None, None, Some(target)))?
        .into_iter()
        .filter(|entry| {
            !(matches!(
                entry.question_key.as_str(),
                "unit_count" | "package_name" | "module_count"
            ) || entry.question_key.starts_with("unit_")
                || (entry.question_key.starts_with("module_")
                    && entry.question_key.ends_with("_name")))
        })
        .collect())
}

async fn regenerate_unit(
    hooks: &Hooks,
    decisions: &Decisions,
    unit: &mut Unit,
    input: &RepairReplay,
) -> Result<bool> {
    let Some(id) = input.force_id else {
        return Ok(false);
    };
    if input.regenerate || input.forced.is_none() {
        return Ok(false);
    }
    let Some(entry) = input.path.iter().find(|entry| {
        entry.decision_id == id && entry.near_tie && entry.kind == DecisionKind::Leaf
    }) else {
        return Ok(false);
    };
    let Some(forced) = input.forced.as_deref().filter(|forced| {
        entry
            .alternatives
            .iter()
            .any(|alternative| alternative.label == *forced)
    }) else {
        return Ok(false);
    };
    let builder = python_builder::create_builder(
        Arc::clone(&hooks.shared),
        hooks.input(
            unit,
            decisions.clone(),
            None,
            None,
            Some(replay(input, input.path.clone(), true)),
        ),
    )?;
    let parent = hooks.parent(unit);
    let scope = Scope {
        names: unit
            .params
            .iter()
            .map(|param| (param.clone(), Symbol::of(SymbolKind::Parameter)))
            .collect(),
        parent: Some(&parent),
        function: true,
        looping: false,
    };
    let mut body = Vec::new();
    let attempt = async {
        builder.block(&mut body, &scope, 1, "function_body").await?;
        let source = hooks.render(unit, &body).await?;
        hooks.check(unit, &source).await
    }
    .await;
    if !matches!(attempt, Ok(None)) {
        return Ok(false);
    }
    unit.body = body;
    hooks.context.consume_alternative(id, forced)?;
    Ok(true)
}

async fn finish(
    shared: &Shared,
    context: &RunContext,
    target: &str,
    tree: PythonNode,
    units: &[Unit],
    layout: Option<&Layout>,
    decisions: &Decisions,
) -> Result<IndexMap<String, String>> {
    let signal = decisions.signal();
    let files = if let Some(layout) = layout {
        let body: Vec<PythonNode> = tree
            .get("body")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|statement| {
                !units.iter().any(|unit| {
                    statement.get("_type").and_then(Value::as_str) == Some("FunctionDef")
                        && statement.get("name").and_then(Value::as_str) == Some(unit.name.as_str())
                })
            })
            .cloned()
            .collect();
        let trees = python_units::assemble_project(&body, units, layout);
        let mut files = IndexMap::new();
        for (path, tree) in trees {
            let source =
                python_ast::unparse_python(&tree, signal, shared.options.max_bytes, context)
                    .await?;
            files.insert(path, source);
        }
        python_ast::validate_python_project(&files, signal, None, context).await?;
        for (path, source) in &files {
            let module = if path == "main.py" {
                Some("main".to_owned())
            } else {
                path.strip_suffix(".py").map(|path| path.replace('/', "."))
            };
            let file_units: Vec<Unit> = units
                .iter()
                .filter(|unit| unit.module == module)
                .cloned()
                .collect();
            record_lines(context, path, target, &shared.field, source, &file_units)?;
        }
        files
    } else {
        let source =
            python_ast::unparse_python(&tree, signal, shared.options.max_bytes, context).await?;
        python_ast::validate_python_source(&source, signal, context).await?;
        record_lines(context, target, target, &shared.field, &source, units)?;
        IndexMap::from([(target.to_owned(), source)])
    };
    let shown = files
        .get("main.py")
        .or_else(|| files.values().next())
        .cloned()
        .unwrap_or_default();
    shared
        .options
        .emit(TextUpdate {
            field: shared.field.clone(),
            value: shown.clone(),
            done: true,
            change: Some(TextChange::Replace {
                replace: shown.clone(),
            }),
            progress: Some(TextProgress {
                decoder: Decoder::Ast,
                step: u64::try_from(shared.budget.load(Ordering::SeqCst)).unwrap_or(u64::MAX),
                cursor: grid::grid_cursor(&shown),
                grid: None,
                bytes: None,
                ast: Some(AstProgress {
                    production: "complete".to_owned(),
                    slot: "module".to_owned(),
                    ..AstProgress::default()
                }),
            }),
        })
        .await?;
    Ok(files)
}

pub async fn generate_python_ast_files(
    decisions: &Decisions,
    state: &State,
    field: &str,
    options: &GenerateOptions,
    project: bool,
    target: Option<&str>,
    repair: Option<&RepairReplay>,
) -> Result<PythonGeneration> {
    let target = target
        .or_else(|| {
            state
                .get("argumentsSoFar")
                .and_then(|arguments| arguments.get("path"))
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty())
        })
        .unwrap_or(field);
    let context = options
        .context
        .clone()
        .unwrap_or_else(|| decisions.run_context().clone());
    let compact = grid::compact_context(state);
    let task = state.get("task");
    let mut objective = task
        .and_then(|task| task.get("prompt"))
        .map_or_else(String::new, crate::types::text_of);
    if let Some(updates) = task
        .and_then(|task| task.get("updates"))
        .and_then(Value::as_array)
    {
        for update in updates {
            objective.push('\n');
            objective.push_str(&crate::types::text_of(update));
        }
    }
    let task_text = python_units::normalize_unit_task(&objective);
    let mut options = options.clone();
    options.context = Some(context.clone());
    let vocab = python_ast::vocabulary(&objective);
    let shared = Arc::new(Shared {
        context: compact,
        field: field.to_owned(),
        options,
        vocab,
        objective: objective.clone(),
        max_depth: 8,
        budget: AtomicUsize::new(0),
        target: Some(target.to_owned()),
    });
    context.record_generation_task(target, &task_text, project)?;
    let cached = python_units::load_unit_cache(&context, target, &task_text)?
        .filter(|entry| entry.layout.is_some() == project);
    let reused = cached.is_some();
    let mut units: Vec<Unit> = cached
        .as_ref()
        .map(|entry| {
            entry
                .units
                .iter()
                .map(python_units::unit_from_cached)
                .collect()
        })
        .unwrap_or_default();
    let mut layout = cached.as_ref().and_then(|entry| entry.layout.clone());
    let mut root = python_builder::create_builder(
        Arc::clone(&shared),
        root_input(
            &shared,
            decisions,
            units.iter().map(Unit::peer).collect(),
            repair.and_then(|input| {
                input
                    .module_path
                    .clone()
                    .map(|path| replay(input, path, input.unit.is_none()))
            }),
        ),
    )?;
    let mut root_scope = Scope::default();
    if !reused {
        if project {
            layout = Some(python_units::decompose_layout(&root, &root_scope).await?);
        }
        units = python_units::decompose(
            &root,
            &root_scope,
            &shared.vocab,
            &mut Vec::new(),
            layout.as_ref(),
        )
        .await?;
    }
    for unit in &units {
        root_scope
            .names
            .insert(unit.name.clone(), Symbol::function(unit.arity));
    }
    let peers: Vec<Peer> = units.iter().map(Unit::peer).collect();
    root.set_peers(peers.clone());
    let hooks = Hooks {
        decisions: decisions.clone(),
        shared: Arc::clone(&shared),
        context: context.clone(),
        target: target.to_owned(),
        peers,
        root_names: root_scope.names.clone(),
        package_names: units
            .iter()
            .filter(|unit| !unit.is_entry())
            .map(|unit| (unit.name.clone(), Symbol::function(unit.arity)))
            .collect(),
        drafts: Arc::new(Mutex::new(IndexMap::new())),
        validated: Mutex::new(
            cached
                .as_ref()
                .map(|entry| {
                    entry
                        .units
                        .iter()
                        .filter(|unit| unit.body.is_some())
                        .map(|unit| unit.name.clone())
                        .collect()
                })
                .unwrap_or_default(),
        ),
        units: units.clone(),
    };
    if reused {
        for unit in &mut units {
            if hooks
                .validated
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&unit.name)
            {
                let source = hooks.render(unit, &unit.body).await?;
                if hooks.check(unit, &source).await?.is_some() {
                    hooks
                        .validated
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&unit.name);
                    unit.body.clear();
                }
            }
        }
    }
    let mut outcome = None;
    let mut repaired_unit = None;
    if let Some(input) = repair.filter(|input| input.unit.is_some())
        && let Some(unit) = units
            .iter_mut()
            .find(|unit| Some(&unit.name) == input.unit.as_ref())
    {
        if regenerate_unit(&hooks, decisions, unit, input).await? {
            hooks.validated(unit, None)?;
            repaired_unit = Some(unit.clone());
            outcome = Some(RepairOutcome {
                kind: RepairKind::UnitReplay,
                decision_id: input.force_id,
                forced: input.forced.clone(),
            });
        } else {
            unit.body.clear();
            hooks
                .validated
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&unit.name);
            python_units::invalidate_cached_bodies(
                &context,
                target,
                Some(std::slice::from_ref(&unit.name)),
            )?;
            outcome = Some(RepairOutcome {
                kind: RepairKind::UnitRegeneration,
                decision_id: None,
                forced: None,
            });
        }
    }
    let mut pending: Vec<Unit> = {
        let validated = hooks
            .validated
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        units
            .iter()
            .filter(|unit| !validated.contains(&unit.name))
            .cloned()
            .collect()
    };
    let filled = python_units::fill_units(&mut pending, decisions, &hooks).await;
    for unit in &mut units {
        if let Some(pending) = pending.iter().find(|pending| pending.name == unit.name) {
            unit.body.clone_from(&pending.body);
        }
    }
    let entries = {
        let validated = hooks
            .validated
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        units
            .iter()
            .map(|unit| python_units::unit_to_cached(unit, validated.contains(&unit.name)))
            .collect()
    };
    python_units::save_unit_cache(
        &context,
        target,
        UnitCacheEntry {
            task: task_text,
            units: entries,
            layout: layout.clone(),
        },
    )?;
    filled?;
    let mut body: Vec<PythonNode> = units.iter().map(Unit::def).collect();
    root.block(&mut body, &root_scope, 0, "module_body").await?;
    let main = body.get(units.len()..).unwrap_or_default();
    let tree = module(python_units::assemble(main, &units));
    let files = finish(
        &shared,
        &context,
        target,
        tree,
        &units,
        layout.as_ref(),
        decisions,
    )
    .await?;
    if let Some(repaired) = repaired_unit {
        python_units::commit_repaired_unit(&context, target, &repaired, &units)?;
    }
    if outcome.is_none()
        && repair.is_some_and(|input| input.unit.is_none() && input.module_path.is_some())
    {
        outcome = repair.map(|input| RepairOutcome {
            kind: RepairKind::ModuleSubstitution,
            decision_id: input.force_id,
            forced: input.forced.clone(),
        });
    }
    Ok(PythonGeneration { files, outcome })
}

pub async fn generate_python_ast(
    decisions: &Decisions,
    state: &State,
    field: &str,
    options: &GenerateOptions,
) -> Result<String> {
    let generated =
        generate_python_ast_files(decisions, state, field, options, false, None, None).await?;
    generated
        .files
        .get(field)
        .cloned()
        .ok_or_else(|| Error::failed("Python generation returned no source."))
}

pub async fn generate_python_project(
    decisions: &Decisions,
    state: &State,
    field: &str,
    options: &GenerateOptions,
) -> Result<IndexMap<String, String>> {
    Ok(
        generate_python_ast_files(decisions, state, field, options, true, None, None)
            .await?
            .files,
    )
}

pub async fn repair_python_failure(
    decisions: &Decisions,
    context: &RunContext,
    attribution: &FailureAttribution,
    options: &GenerateOptions,
) -> Result<Option<RepairedPython>> {
    let Some(task) = context.generation_task_for(&attribution.target)? else {
        return Ok(None);
    };
    let Some(cache) = context.units(&attribution.target)? else {
        return Ok(None);
    };
    let module_path = module_entries(context, &attribution.field, &attribution.target)?;
    let state = json!({ "task": { "prompt": task.task, "turn": 0, "updates": [] }, "field": attribution.field });
    let state = state
        .as_object()
        .ok_or_else(|| Error::failed("Invalid Python repair state."))?;
    let mut options = options.clone();
    options.context = Some(context.clone());
    let attempt = if let Some(unit) = &attribution.unit {
        python_units::unit_attempt_path(
            context,
            &attribution.field,
            unit,
            attribution.scope.as_deref(),
            Some(&attribution.target),
        )?
        .entries
    } else {
        module_path.clone()
    };
    let mut notes = Vec::new();
    if let Some(id) = attribution.decision_id
        && let Some(entry) = attempt.iter().find(|entry| {
            entry.decision_id == id && entry.near_tie && entry.kind == DecisionKind::Leaf
        })
    {
        for forced in attribution.forced.iter().filter(|label| {
            entry
                .alternatives
                .iter()
                .any(|alternative| alternative.label == **label)
        }) {
            let input = RepairReplay {
                unit: attribution.unit.clone(),
                path: attempt.clone(),
                force_id: Some(id),
                forced: Some(forced.clone()),
                module_path: Some(module_path.clone()),
                regenerate: false,
            };
            match generate_python_ast_files(
                decisions,
                state,
                &attribution.field,
                &options,
                task.project,
                Some(&attribution.target),
                Some(&input),
            )
            .await
            {
                Ok(generated) => {
                    context.consume_alternative(id, forced)?;
                    return Ok(Some(RepairedPython {
                        files: generated.files,
                        outcome: generated.outcome.unwrap_or(RepairOutcome {
                            kind: RepairKind::None,
                            decision_id: None,
                            forced: None,
                        }),
                    }));
                }
                Err(error) => notes.push(error.to_string()),
            }
        }
    }
    if let Some(unit) = &attribution.unit {
        for (candidate, body) in context
            .candidates_for(&attribution.target, unit)?
            .iter()
            .enumerate()
        {
            let Some(current) = cache.units.iter().find(|cached| cached.name == *unit) else {
                continue;
            };
            if current.body.as_ref() == Some(body) {
                continue;
            }
            let mut reuse = cache.clone();
            if let Some(cached) = reuse.units.iter_mut().find(|cached| cached.name == *unit) {
                cached.body = Some(body.clone());
            }
            context.set_units(&attribution.target, Some(reuse))?;
            let generated = generate_python_ast_files(
                decisions,
                state,
                &attribution.field,
                &options,
                task.project,
                Some(&attribution.target),
                Some(&RepairReplay {
                    module_path: Some(module_path.clone()),
                    ..RepairReplay::default()
                }),
            )
            .await;
            match generated {
                Ok(generated) => {
                    context.record_kept_candidate(
                        &attribution.target,
                        unit,
                        u64::try_from(candidate).unwrap_or(u64::MAX),
                    )?;
                    let units: Vec<Unit> = context
                        .units(&attribution.target)?
                        .map(|entry| {
                            entry
                                .units
                                .iter()
                                .map(python_units::unit_from_cached)
                                .collect()
                        })
                        .unwrap_or_default();
                    if let Some(repaired) = units.iter().find(|entry| entry.name == *unit) {
                        python_units::commit_repaired_unit(
                            context,
                            &attribution.target,
                            repaired,
                            &units,
                        )?;
                    }
                    return Ok(Some(RepairedPython {
                        files: generated.files,
                        outcome: RepairOutcome {
                            kind: RepairKind::CandidateReuse,
                            decision_id: None,
                            forced: None,
                        },
                    }));
                }
                Err(error) => {
                    notes.push(error.to_string());
                    context.set_units(&attribution.target, Some(cache.clone()))?;
                }
            }
        }
    }
    let generated = if attribution.unit.is_some() {
        generate_python_ast_files(
            decisions,
            state,
            &attribution.field,
            &options,
            task.project,
            Some(&attribution.target),
            Some(&RepairReplay {
                unit: attribution.unit.clone(),
                module_path: Some(module_path),
                regenerate: true,
                ..RepairReplay::default()
            }),
        )
        .await
    } else {
        python_units::drop_unit_cache(context, &attribution.target)?;
        generate_python_ast_files(
            decisions,
            state,
            &attribution.field,
            &options,
            task.project,
            Some(&attribution.target),
            None,
        )
        .await
    };
    match generated {
        Ok(generated) => Ok(Some(RepairedPython {
            files: generated.files,
            outcome: generated.outcome.unwrap_or(RepairOutcome {
                kind: RepairKind::ModuleRegeneration,
                decision_id: None,
                forced: None,
            }),
        })),
        Err(error) => {
            context.set_units(&attribution.target, Some(cache))?;
            let unit = attribution.unit.as_deref().unwrap_or("module");
            let line = attribution
                .line
                .map(|line| format!(" at line {line}"))
                .unwrap_or_default();
            let notes = if notes.is_empty() {
                String::new()
            } else {
                format!(" Earlier attempts: {}", notes.join(" | "))
            };
            Err(Error::failed(format!(
                "Python repair could not rebuild {unit} in {}{line}: {error}{notes}",
                attribution.target
            )))
        }
    }
}
