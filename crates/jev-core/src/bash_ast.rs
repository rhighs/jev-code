use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use indexmap::{IndexMap, IndexSet};
use jev_sdk::tree::{self, Children, Production, Slot, TreeOptions, TreeOutcome};
use jev_sdk::{Criteria, Error, Result, Signal};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::decisions::{Decisions, State, json_bytes};
use crate::generation::{GenerateOptions, TextUpdate};
use crate::grid::{MAX_GRID_REQUEST_BYTES, choice_question, compact_context, grid_cursor};
use crate::lang::toolchain::{self, ToolRun};
use crate::pattern::Pattern;
use crate::types::{AstProgress, Decoder, TextChange, TextProgress};

static FILES: Pattern =
    Pattern::new(r"[A-Za-z0-9_./-]+\.(?:py|[cm]?[jt]sx?|sh|json|md|txt|rb|lua|go|c|h|rs)(?-u:\b)");
static EXACT: Pattern = Pattern::new(r"`([^`\n]+)`");
static WORDS: Pattern = Pattern::new(r"[\p{L}\p{N}_./=-]+");
static LITERALS: Pattern = Pattern::new(r#""([^"\n]+)"|'([^'\n]+)'|`([^`\n]+)`"#);
static PROGRAM: Pattern = Pattern::new(r"^[A-Za-z_][A-Za-z0-9_./-]*$");
static NODE: Pattern = Pattern::new(r"\.[cm]?js$");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryOperator {
    #[serde(rename = "|")]
    Pipe,
    #[serde(rename = "&&")]
    And,
    #[serde(rename = "||")]
    Or,
    #[serde(rename = ";")]
    Sequence,
}

impl BinaryOperator {
    fn token(self) -> &'static str {
        match self {
            Self::Pipe => "|",
            Self::And => "&&",
            Self::Or => "||",
            Self::Sequence => ";",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RedirectOperator {
    #[serde(rename = ">")]
    Output,
    #[serde(rename = ">>")]
    Append,
    #[serde(rename = "<")]
    Input,
}

impl RedirectOperator {
    fn token(self) -> &'static str {
        match self {
            Self::Output => ">",
            Self::Append => ">>",
            Self::Input => "<",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Redirect {
    pub operator: RedirectOperator,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum BashAst {
    Command {
        program: String,
        args: Vec<String>,
        redirects: Vec<Redirect>,
    },
    Binary {
        operator: BinaryOperator,
        left: Box<BashAst>,
        right: Box<BashAst>,
    },
    Literal {
        source: String,
    },
}

fn command(program: impl Into<String>, args: Vec<String>) -> BashAst {
    BashAst::Command {
        program: program.into(),
        args,
        redirects: Vec::new(),
    }
}

fn binary(operator: BinaryOperator, left: BashAst, right: BashAst) -> BashAst {
    BashAst::Binary {
        operator,
        left: Box::new(left),
        right: Box::new(right),
    }
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub fn render_bash_ast(tree: &BashAst) -> Result<String> {
    match tree {
        BashAst::Literal { source } => Ok(source.clone()),
        BashAst::Binary {
            operator,
            left,
            right,
        } => {
            let grouped = |child: &BashAst| {
                let source = render_bash_ast(child)?;
                Ok::<_, Error>(if matches!(child, BashAst::Command { .. }) {
                    source
                } else {
                    format!("{{ {source}; }}")
                })
            };
            Ok(format!(
                "{} {} {}",
                grouped(left)?,
                operator.token(),
                grouped(right)?
            ))
        }
        BashAst::Command {
            program,
            args,
            redirects,
        } => {
            if program.is_empty()
                || std::iter::once(program)
                    .chain(args)
                    .chain(redirects.iter().map(|item| &item.path))
                    .any(|word| word.contains('\0'))
            {
                return Err(Error::failed("Invalid Bash AST word."));
            }
            Ok(std::iter::once(quote(program))
                .chain(args.iter().map(|arg| quote(arg)))
                .chain(
                    redirects
                        .iter()
                        .map(|item| format!("{} {}", item.operator.token(), quote(&item.path))),
                )
                .collect::<Vec<_>>()
                .join(" "))
        }
    }
}

pub async fn validate_bash_source(source: &str, signal: &Signal) -> Result<()> {
    toolchain::run_tool(
        "bash",
        &["-n", "-c", source],
        ToolRun {
            name: "Bash AST syntax",
            signal,
            timeout: Duration::from_secs(5),
            cwd: None,
            env: &[],
            missing: None,
        },
    )
    .await
    .map_err(Into::into)
}

fn rightmost(tree: &mut BashAst) -> Result<(&mut Vec<String>, &mut Vec<Redirect>)> {
    match tree {
        BashAst::Command {
            args, redirects, ..
        } => Ok((args, redirects)),
        BashAst::Binary { right, .. } => rightmost(right),
        BashAst::Literal { .. } => Err(Error::failed("Redirect requires a simple command.")),
    }
}

enum Connector {
    End,
    Binary(BinaryOperator, BashAst),
    Redirect(Redirect, Box<Connector>),
}

impl Connector {
    fn apply(self, mut left: BashAst) -> Result<BashAst> {
        match self {
            Self::End => Ok(left),
            Self::Binary(operator, right) => Ok(binary(operator, left, right)),
            Self::Redirect(redirect, next) => {
                rightmost(&mut left)?.1.push(redirect);
                next.apply(left)
            }
        }
    }
}

enum Part {
    Ast(BashAst),
    Arguments(Vec<String>, Connector),
    Connector(Connector),
}

fn children(slot: Slot<Part>) -> Children<Part> {
    IndexMap::from([("next".into(), slot)])
}

fn take(mut children: IndexMap<String, Part>) -> Result<Part> {
    children
        .shift_remove("next")
        .ok_or_else(|| Error::failed("Missing Bash tree child."))
}

fn ast(value: Part) -> Result<BashAst> {
    match value {
        Part::Ast(value) => Ok(value),
        _ => Err(Error::failed("Expected a Bash command tree.")),
    }
}

fn connect(value: Part) -> Result<Connector> {
    match value {
        Part::Connector(value) => Ok(value),
        _ => Err(Error::failed("Expected a Bash connector.")),
    }
}

struct Spec {
    semantic: String,
    criteria: Criteria,
    tokens: Vec<String>,
}

#[derive(Clone)]
struct Request {
    input: State,
    instruction: String,
}

struct Progress {
    step: usize,
    preview: Option<BashAst>,
    pending: Option<BinaryOperator>,
    specs: IndexMap<String, Spec>,
    requests: IndexMap<String, Request>,
    observed: State,
}

struct Builder {
    decisions: Decisions,
    context: State,
    field: String,
    options: GenerateOptions,
    programs: Vec<String>,
    arguments: Vec<String>,
    paths: Vec<String>,
    progress: Mutex<Progress>,
}

impl Builder {
    fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn register(
        &self,
        id: String,
        semantic: &str,
        description: String,
        tokens: Vec<String>,
        productions: Vec<Production<Part>>,
    ) -> Slot<Part> {
        let criteria = productions
            .iter()
            .map(|production| (production.id.clone(), production.description.clone()))
            .collect();
        self.progress().specs.insert(
            id.clone(),
            Spec {
                semantic: semantic.into(),
                criteria,
                tokens,
            },
        );
        Slot {
            id,
            description,
            productions,
        }
    }

    fn request(&self, id: &str) -> Result<Request> {
        let mut progress = self.progress();
        if let Some(request) = progress.requests.get(id) {
            return Ok(request.clone());
        }
        progress.step += 1;
        if progress.step > self.options.max_steps.min(96) {
            return Err(Error::limit("Bash AST production budget exhausted."));
        }
        self.decisions.throw_if_aborted()?;
        let spec = progress.specs.get(id).ok_or_else(|| {
            Error::failed(format!("Missing Bash tree selection metadata for {id}."))
        })?;
        let mut input = self.context.clone();
        input.insert("generation".into(), json!({"field": self.field, "phase": "bash_ast", "slot": spec.semantic, "partialAst": progress.preview, "tokens": spec.tokens}));
        let instruction = format!(
            "Choose a valid Bash AST production for {}. Follow the objective, use real files and the shortest correct command. Arguments are literal words rendered with shell quoting. Finish when the command is complete.",
            spec.semantic
        );
        if json_bytes(
            &json!({"state": input, "questions": {"selection": choice_question(&instruction, &spec.criteria)}}),
        ) > MAX_GRID_REQUEST_BYTES
        {
            return Err(Error::limit(
                "Bash AST decision exceeds the request budget.",
            ));
        }
        progress.observed.clone_from(&input);
        let request = Request { input, instruction };
        progress.requests.insert(id.into(), request.clone());
        Ok(request)
    }

    async fn emit(&self, value: String, done: bool, ast: Option<AstProgress>) -> Result<()> {
        let step = u64::try_from(self.progress().step).unwrap_or(u64::MAX);
        let progress = TextProgress {
            decoder: Decoder::Ast,
            step,
            cursor: grid_cursor(&value),
            bytes: Some(u64::try_from(value.len()).unwrap_or(u64::MAX)),
            grid: None,
            ast,
        };
        self.options
            .emit(TextUpdate {
                field: self.field.clone(),
                change: Some(TextChange::Replace {
                    replace: value.clone(),
                }),
                value,
                done,
                progress: Some(progress),
            })
            .await
    }

    async fn selected(&self, id: &str, production: &str) -> Result<()> {
        self.request(id)?;
        let (preview, slot) = {
            let progress = self.progress();
            let preview = progress
                .preview
                .as_ref()
                .map(render_bash_ast)
                .transpose()?
                .unwrap_or_default();
            let slot = progress
                .specs
                .get(id)
                .ok_or_else(|| Error::failed("Missing Bash tree selection metadata."))?
                .semantic
                .clone();
            (preview, slot)
        };
        self.emit(
            preview,
            false,
            Some(AstProgress {
                slot,
                production: production.into(),
                ..AstProgress::default()
            }),
        )
        .await?;
        self.progress().requests.shift_remove(id);
        Ok(())
    }

    fn command(self: &Arc<Self>, index: usize, next_connector: Option<usize>) -> Slot<Part> {
        let id = format!("bash-program-{index}");
        let productions = self
            .programs
            .iter()
            .enumerate()
            .map(|(i, program)| {
                let builder = Arc::clone(self);
                let id = id.clone();
                let program = program.clone();
                let assembled_program = program.clone();
                tree::branch(
                    format!("word_{i}"),
                    program.clone(),
                    move || async move {
                        builder.selected(&id, &format!("word_{i}")).await?;
                        let current = command(&program, Vec::new());
                        {
                            let mut progress = builder.progress();
                            let pending = progress.pending.take();
                            progress.preview = Some(match (progress.preview.take(), pending) {
                                (Some(left), Some(operator)) => binary(operator, left, current),
                                _ => current,
                            });
                        }
                        Ok(children(builder.arguments(
                            index,
                            program,
                            Vec::new(),
                            0,
                            next_connector,
                        )))
                    },
                    {
                        let program = assembled_program;
                        move |values| async move {
                            let Part::Arguments(args, connector) = take(values)? else {
                                return Err(Error::failed("Expected Bash arguments."));
                            };
                            Ok(Part::Ast(connector.apply(command(program, args))?))
                        }
                    },
                )
            })
            .collect();
        self.register(
            id,
            "program",
            "the executable program for a Bash command".into(),
            self.programs.clone(),
            productions,
        )
    }

    fn arguments(
        self: &Arc<Self>,
        index: usize,
        program: String,
        args: Vec<String>,
        count: usize,
        next_connector: Option<usize>,
    ) -> Slot<Part> {
        let id = format!("bash-argument-{index}-{count}");
        let mut productions = self
            .arguments
            .iter()
            .enumerate()
            .filter(|(_, value)| !args.contains(value))
            .map(|(i, value)| {
                let builder = Arc::clone(self);
                let id = id.clone();
                let production = format!("word_{i}");
                let description = json!(value).to_string();
                if count == 15 {
                    return tree::complete(production.clone(), description, move || async move {
                        builder.selected(&id, &production).await?;
                        Err(Error::limit("Bash AST argument budget exhausted."))
                    });
                }
                let value = value.clone();
                let program = program.clone();
                let mut args = args.clone();
                tree::branch(
                    production.clone(),
                    description,
                    move || async move {
                        builder.selected(&id, &production).await?;
                        {
                            let mut progress = builder.progress();
                            let preview = progress
                                .preview
                                .as_mut()
                                .ok_or_else(|| Error::failed("Missing Bash command preview."))?;
                            rightmost(preview)?.0.push(value.clone());
                        }
                        args.push(value);
                        Ok(children(builder.arguments(
                            index,
                            program,
                            args,
                            count + 1,
                            next_connector,
                        )))
                    },
                    |values| async move { take(values) },
                )
            })
            .collect::<Vec<_>>();
        let builder = Arc::clone(self);
        let selected_id = id.clone();
        let end = if let Some(next) = next_connector {
            tree::branch(
                "END",
                "No more arguments are needed.",
                move || async move {
                    builder.selected(&selected_id, "END").await?;
                    Ok(children(builder.connector(next)))
                },
                move |values| async move { Ok(Part::Arguments(args, connect(take(values)?)?)) },
            )
        } else {
            tree::complete("END", "No more arguments are needed.", move || async move {
                builder.selected(&selected_id, "END").await?;
                Ok(Part::Arguments(args, Connector::End))
            })
        };
        productions.push(end);
        self.register(
            id,
            "argument",
            format!("the next argument for {program}"),
            self.arguments.clone(),
            productions,
        )
    }

    fn redirect(self: &Arc<Self>, count: usize, operator: RedirectOperator) -> Slot<Part> {
        let id = format!("bash-redirect-path-{count}");
        let productions = self
            .paths
            .iter()
            .enumerate()
            .map(|(i, path)| {
                let builder = Arc::clone(self);
                let id = id.clone();
                let redirect = Redirect {
                    operator,
                    path: path.clone(),
                };
                let assembled = redirect.clone();
                let production = format!("word_{i}");
                if count == 7 {
                    return tree::complete(production.clone(), path.clone(), move || async move {
                        builder.selected(&id, &production).await?;
                        let mut progress = builder.progress();
                        let preview = progress
                            .preview
                            .as_mut()
                            .ok_or_else(|| Error::failed("Missing Bash command preview."))?;
                        rightmost(preview)?.1.push(redirect);
                        Ok(Part::Connector(Connector::Redirect(
                            assembled,
                            Box::new(Connector::End),
                        )))
                    });
                }
                tree::branch(
                    production.clone(),
                    path.clone(),
                    move || async move {
                        builder.selected(&id, &production).await?;
                        {
                            let mut progress = builder.progress();
                            let preview = progress
                                .preview
                                .as_mut()
                                .ok_or_else(|| Error::failed("Missing Bash command preview."))?;
                            rightmost(preview)?.1.push(redirect);
                        }
                        Ok(children(builder.connector(count + 1)))
                    },
                    move |values| async move {
                        Ok(Part::Connector(Connector::Redirect(
                            assembled,
                            Box::new(connect(take(values)?)?),
                        )))
                    },
                )
            })
            .collect();
        self.register(
            id,
            "redirect_path",
            "the redirect path".into(),
            self.paths.clone(),
            productions,
        )
    }

    fn connector(self: &Arc<Self>, count: usize) -> Slot<Part> {
        let id = format!("bash-connector-{count}");
        let builder = Arc::clone(self);
        let selected_id = id.clone();
        let mut productions = vec![tree::complete(
            "END",
            "Complete command tree.",
            move || async move {
                builder.selected(&selected_id, "END").await?;
                Ok(Part::Connector(Connector::End))
            },
        )];
        for (production, description, operator) in [
            (
                "pipe",
                "Pipe stdout into another command.",
                BinaryOperator::Pipe,
            ),
            (
                "and",
                "Run another command only on success (&&).",
                BinaryOperator::And,
            ),
            (
                "or",
                "Run another command only on failure (||).",
                BinaryOperator::Or,
            ),
            (
                "sequence",
                "Run another command (;).",
                BinaryOperator::Sequence,
            ),
        ] {
            let builder = Arc::clone(self);
            let id = id.clone();
            productions.push(tree::branch(
                production,
                description,
                move || async move {
                    builder.selected(&id, production).await?;
                    builder.progress().pending = Some(operator);
                    Ok(children(builder.command(
                        count + 1,
                        if count == 7 { None } else { Some(count + 1) },
                    )))
                },
                move |values| async move {
                    let right = ast(take(values)?)?;
                    if count == 7 {
                        return Err(Error::limit("Bash AST connector budget exhausted."));
                    }
                    Ok(Part::Connector(Connector::Binary(operator, right)))
                },
            ));
        }
        for (production, description, operator) in [
            (
                "output",
                "Redirect stdout to a file (>).",
                RedirectOperator::Output,
            ),
            (
                "append",
                "Append stdout to a file (>>).",
                RedirectOperator::Append,
            ),
            (
                "input",
                "Read stdin from a file (<).",
                RedirectOperator::Input,
            ),
        ] {
            let builder = Arc::clone(self);
            let id = id.clone();
            productions.push(tree::branch(
                production,
                description,
                move || async move {
                    builder.selected(&id, production).await?;
                    Ok(children(builder.redirect(count, operator)))
                },
                move |values| async move {
                    let value = take(values)?;
                    if count == 7 {
                        return Err(Error::limit("Bash AST connector budget exhausted."));
                    }
                    Ok(value)
                },
            ));
        }
        self.register(
            id,
            "connector",
            "the next Bash connector or redirect".into(),
            Vec::new(),
            productions,
        )
    }

    fn root(self: &Arc<Self>, plans: Vec<BashAst>) -> Result<Slot<Part>> {
        let builder = Arc::clone(self);
        let mut productions = vec![tree::branch(
            "compose",
            "Compose a new command tree from program, argument, redirect and operator productions.",
            move || async move {
                builder.selected("bash-plan", "compose").await?;
                Ok(children(builder.command(0, Some(0))))
            },
            |values| async move { take(values) },
        )];
        for (i, plan) in plans.into_iter().take(200).enumerate() {
            let builder = Arc::clone(self);
            productions.push(tree::complete(
                format!("plan_{i}"),
                render_bash_ast(&plan)?,
                move || async move {
                    builder.selected("bash-plan", &format!("plan_{i}")).await?;
                    builder.progress().preview = Some(plan.clone());
                    Ok(Part::Ast(plan))
                },
            ));
        }
        Ok(self.register(
            "bash-plan".into(),
            "plan",
            "the root Bash command plan".into(),
            Vec::new(),
            productions,
        ))
    }
}

fn verification_plans(files: &IndexSet<String>, objective: &str) -> Vec<BashAst> {
    let mut plans = EXACT
        .first_group(objective)
        .into_iter()
        .filter(|source| !files.contains(*source))
        .map(|source| BashAst::Literal {
            source: source.into(),
        })
        .collect::<Vec<_>>();
    for file in files {
        let base = file
            .rsplit('/')
            .next()
            .unwrap_or(file)
            .rsplit_once('.')
            .map_or(file.as_str(), |(base, _)| base);
        let program = if file.ends_with(".py") {
            Some("python3")
        } else if NODE.is_match(file) || file.ends_with(".ts") {
            Some("node")
        } else if file.ends_with(".sh") {
            Some("bash")
        } else if file.ends_with(".rb") {
            Some("ruby")
        } else if file.ends_with(".lua") {
            Some("lua")
        } else if file.ends_with(".go") {
            Some("go")
        } else {
            None
        };
        if let Some(program) = program {
            let args = if file.ends_with(".ts") {
                vec!["--experimental-strip-types".into(), file.clone()]
            } else if file.ends_with(".go") {
                vec!["run".into(), file.clone()]
            } else {
                vec![file.clone()]
            };
            plans.push(command(program, args));
        }
        for (extension, compiler) in [(".c", "gcc"), (".rs", "rustc")] {
            if file.ends_with(extension) {
                plans.push(binary(
                    BinaryOperator::And,
                    command(compiler, vec!["-o".into(), base.into(), file.clone()]),
                    command(format!("./{base}"), Vec::new()),
                ));
            }
        }
    }
    plans
}

pub async fn generate_bash_ast(
    decisions: &Decisions,
    state: &State,
    field: &str,
    options: &GenerateOptions,
) -> Result<String> {
    decisions.throw_if_aborted()?;
    let task = state.get("task");
    let prompt = task
        .and_then(|task| task.get("prompt"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let updates = task
        .and_then(|task| task.get("updates"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    let objective = std::iter::once(prompt)
        .chain(updates)
        .collect::<Vec<_>>()
        .join("\n");
    let mut files = FILES
        .find_all(&objective)
        .into_iter()
        .map(str::to_owned)
        .collect::<IndexSet<_>>();
    files.extend(
        state
            .get("recent")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|record| record.get("args")?.get("path")?.as_str())
            .map(str::to_owned),
    );
    files.extend(
        state
            .get("workspace")
            .and_then(|workspace| workspace.get("files"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .take(100)
            .filter_map(Value::as_str)
            .map(str::to_owned),
    );
    let plans = verification_plans(&files, &objective);
    let words = WORDS.find_all(&objective);
    let programs = [
        "python3", "node", "npm", "git", "ls", "cat", "printf", "echo", "test", "bash", "pytest",
        "rg", "find", "pwd", "wc", "head", "tail", "sed", "awk", "mkdir", "cp", "mv", "rm", "curl",
        "cargo", "go", "make",
    ]
    .into_iter()
    .chain(words.iter().copied().filter(|word| PROGRAM.is_match(word)))
    .collect::<IndexSet<_>>()
    .into_iter()
    .take(200)
    .map(str::to_owned)
    .collect();
    let arguments = files
        .iter()
        .cloned()
        .chain(
            LITERALS
                .first_group(&objective)
                .into_iter()
                .map(str::to_owned),
        )
        .chain(
            [
                "test",
                "run",
                "build",
                "typecheck",
                "-m",
                "py_compile",
                "-c",
                "--version",
                "--check",
                "--experimental-strip-types",
                "-n",
                "-l",
                "-a",
                "-p",
                ".",
                "1",
                "2",
                "5",
                "10",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .chain(words.into_iter().map(str::to_owned))
        .collect::<IndexSet<_>>()
        .into_iter()
        .take(240)
        .collect();
    let paths = files
        .into_iter()
        .chain(std::iter::once("/dev/null".into()))
        .collect::<IndexSet<_>>()
        .into_iter()
        .collect();
    let builder = Arc::new(Builder {
        decisions: decisions.clone(),
        context: compact_context(state),
        field: field.into(),
        options: options.clone(),
        programs,
        arguments,
        paths,
        progress: Mutex::new(Progress {
            step: 0,
            preview: None,
            pending: None,
            specs: IndexMap::new(),
            requests: IndexMap::new(),
            observed: state.clone(),
        }),
    });
    let observed = Arc::clone(&builder);
    let session = decisions.public_session(Arc::new(move || observed.progress().observed.clone()));
    let state_hook = Arc::clone(&builder);
    let instruction_hook = Arc::clone(&builder);
    let outcome = tree::run_tree(
        builder.root(plans)?,
        &session,
        TreeOptions {
            state: Some(Arc::new(move |id, _| Ok(state_hook.request(id)?.input))),
            instructions: Some(Arc::new(move |id, _| {
                Ok(instruction_hook.request(id)?.instruction)
            })),
            ..TreeOptions::default()
        },
    )
    .await;
    decisions.throw_if_aborted()?;
    let value = match outcome {
        TreeOutcome::Completed(value) => value,
        TreeOutcome::Invalid(detail) => return Err(Error::failed(detail)),
        TreeOutcome::Failed(error) => return Err(error),
    };
    let source = render_bash_ast(&ast(value)?)?;
    if source.len() > options.max_bytes {
        return Err(Error::limit("Bash AST exceeds its source byte budget."));
    }
    validate_bash_source(&source, decisions.signal()).await?;
    builder.emit(source.clone(), true, None).await?;
    Ok(source)
}
