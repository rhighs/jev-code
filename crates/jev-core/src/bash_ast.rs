use std::time::Duration;

use futures_util::future::BoxFuture;
use indexmap::IndexSet;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::client;
use crate::decisions::{Criteria, Decisions, State, json_bytes};
use crate::error::{Error, Result};
use crate::generation::{GenerateOptions, TextUpdate};
use crate::grid::{MAX_GRID_REQUEST_BYTES, compact_context, grid_cursor};
use crate::lang::toolchain::{self, ToolRun};
use crate::pattern::Pattern;
use crate::signal::Signal;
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Redirect {
    pub operator: RedirectOperator,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

pub(crate) fn quote(value: &str) -> String {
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

struct Builder<'a> {
    decisions: &'a Decisions,
    context: State,
    field: &'a str,
    options: &'a GenerateOptions,
    programs: Vec<String>,
    arguments: Vec<String>,
    paths: Vec<String>,
    step: usize,
    preview: Option<BashAst>,
    pending: Option<BinaryOperator>,
}

impl Builder<'_> {
    async fn emit(&self, value: String, done: bool, ast: Option<AstProgress>) -> Result<()> {
        let step = u64::try_from(self.step).unwrap_or(u64::MAX);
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
                field: self.field.to_owned(),
                change: Some(TextChange::Replace {
                    replace: value.clone(),
                }),
                value,
                done,
                progress: Some(progress),
            })
            .await
    }

    async fn pick(&mut self, slot: &str, tokens: &[String], criteria: &Criteria) -> Result<String> {
        self.step += 1;
        if self.step > self.options.max_steps.min(96) {
            return Err(Error::limit("Bash AST production budget exhausted."));
        }
        self.decisions.throw_if_aborted()?;
        let mut input = self.context.clone();
        input.insert(
            "generation".into(),
            json!({
                "field": self.field,
                "phase": "bash_ast",
                "slot": slot,
                "partialAst": self.preview,
                "tokens": tokens,
            }),
        );
        let instruction = format!(
            "Choose a valid Bash AST production for {slot}. Follow the objective, use real files and the shortest correct command. Arguments are literal words rendered with shell quoting. Finish when the command is complete."
        );
        if json_bytes(&json!({
            "state": input,
            "questions": { "selection": client::choice_question(&instruction, criteria) }
        })) > MAX_GRID_REQUEST_BYTES
        {
            return Err(Error::limit(
                "Bash AST decision exceeds the request budget.",
            ));
        }
        let production = if criteria.len() == 1 {
            criteria
                .keys()
                .next()
                .cloned()
                .ok_or_else(|| Error::failed("Missing Bash AST production."))?
        } else {
            self.decisions
                .choose(&input, &instruction, criteria)
                .await?
        };
        let preview = self
            .preview
            .as_ref()
            .map(render_bash_ast)
            .transpose()?
            .unwrap_or_default();
        self.emit(
            preview,
            false,
            Some(AstProgress {
                slot: slot.to_owned(),
                production: production.clone(),
                ..AstProgress::default()
            }),
        )
        .await?;
        Ok(production)
    }

    async fn build_root(&mut self, plans: Vec<BashAst>) -> Result<BashAst> {
        let mut criteria = Criteria::new();
        criteria.insert(
            "compose".into(),
            "Compose a new command tree from program, argument, redirect and operator productions."
                .into(),
        );
        let plans: Vec<BashAst> = plans.into_iter().take(200).collect();
        for (i, plan) in plans.iter().enumerate() {
            criteria.insert(format!("plan_{i}"), render_bash_ast(plan)?);
        }
        let chosen = self.pick("plan", &[], &criteria).await?;
        if chosen == "compose" {
            return self.build_command(0).await;
        }
        let index = chosen
            .strip_prefix("plan_")
            .and_then(|raw| raw.parse::<usize>().ok())
            .ok_or_else(|| Error::invalid(format!("Unavailable Bash plan: {chosen}")))?;
        let plan = plans
            .into_iter()
            .nth(index)
            .ok_or_else(|| Error::invalid(format!("Unavailable Bash plan: {chosen}")))?;
        self.preview = Some(plan.clone());
        Ok(plan)
    }

    fn build_command(&mut self, connector: usize) -> BoxFuture<'_, Result<BashAst>> {
        Box::pin(async move {
            let criteria: Criteria = self
                .programs
                .iter()
                .enumerate()
                .map(|(i, program)| (format!("word_{i}"), program.clone()))
                .collect();
            let tokens = self.programs.clone();
            let chosen = self.pick("program", &tokens, &criteria).await?;
            let program = criteria
                .get(&chosen)
                .cloned()
                .ok_or_else(|| Error::invalid(format!("Unavailable Bash program: {chosen}")))?;
            let current = command(&program, Vec::new());
            let pending = self.pending.take();
            self.preview = Some(match (self.preview.take(), pending) {
                (Some(left), Some(operator)) => binary(operator, left, current),
                _ => current,
            });
            let mut args: Vec<String> = Vec::new();
            let arg_tokens = self.arguments.clone();
            for count in 0..=15 {
                let mut arg_criteria: Criteria = self
                    .arguments
                    .iter()
                    .enumerate()
                    .filter(|(_, value)| !args.contains(value))
                    .map(|(i, value)| (format!("word_{i}"), json!(value).to_string()))
                    .collect();
                arg_criteria.insert("END".into(), "No more arguments are needed.".into());
                let chosen = self.pick("argument", &arg_tokens, &arg_criteria).await?;
                if chosen == "END" {
                    break;
                }
                if count == 15 {
                    return Err(Error::limit("Bash AST argument budget exhausted."));
                }
                let index = chosen
                    .strip_prefix("word_")
                    .and_then(|raw| raw.parse::<usize>().ok())
                    .ok_or_else(|| {
                        Error::invalid(format!("Unavailable Bash argument: {chosen}"))
                    })?;
                let value = self.arguments.get(index).cloned().ok_or_else(|| {
                    Error::invalid(format!("Unavailable Bash argument: {chosen}"))
                })?;
                let preview = self
                    .preview
                    .as_mut()
                    .ok_or_else(|| Error::failed("Missing Bash command preview."))?;
                rightmost(preview)?.0.push(value.clone());
                args.push(value);
            }
            let cmd = command(program, args);
            self.build_connector(connector, cmd).await
        })
    }

    fn build_connector(
        &mut self,
        count: usize,
        mut left: BashAst,
    ) -> BoxFuture<'_, Result<BashAst>> {
        Box::pin(async move {
            let criteria = Criteria::from([
                ("END".into(), "Complete command tree.".into()),
                ("pipe".into(), "Pipe stdout into another command.".into()),
                (
                    "and".into(),
                    "Run another command only on success (&&).".into(),
                ),
                (
                    "or".into(),
                    "Run another command only on failure (||).".into(),
                ),
                ("sequence".into(), "Run another command (;).".into()),
                ("output".into(), "Redirect stdout to a file (>).".into()),
                ("append".into(), "Append stdout to a file (>>).".into()),
                ("input".into(), "Read stdin from a file (<).".into()),
            ]);
            let chosen = self.pick("connector", &[], &criteria).await?;
            match chosen.as_str() {
                "END" => Ok(left),
                "pipe" | "and" | "or" | "sequence" => {
                    if count == 7 {
                        return Err(Error::limit("Bash AST connector budget exhausted."));
                    }
                    let operator = match chosen.as_str() {
                        "pipe" => BinaryOperator::Pipe,
                        "and" => BinaryOperator::And,
                        "or" => BinaryOperator::Or,
                        _ => BinaryOperator::Sequence,
                    };
                    self.pending = Some(operator);
                    let right = self.build_command(count + 1).await?;
                    Ok(binary(operator, left, right))
                }
                "output" | "append" | "input" => {
                    if count == 7 {
                        return Err(Error::limit("Bash AST connector budget exhausted."));
                    }
                    let operator = match chosen.as_str() {
                        "output" => RedirectOperator::Output,
                        "append" => RedirectOperator::Append,
                        _ => RedirectOperator::Input,
                    };
                    let path_criteria: Criteria = self
                        .paths
                        .iter()
                        .enumerate()
                        .map(|(i, path)| (format!("word_{i}"), path.clone()))
                        .collect();
                    let path_tokens = self.paths.clone();
                    let chosen = self
                        .pick("redirect_path", &path_tokens, &path_criteria)
                        .await?;
                    let path = path_criteria.get(&chosen).cloned().ok_or_else(|| {
                        Error::invalid(format!("Unavailable redirect path: {chosen}"))
                    })?;
                    let redirect = Redirect { operator, path };
                    let preview = self
                        .preview
                        .as_mut()
                        .ok_or_else(|| Error::failed("Missing Bash command preview."))?;
                    rightmost(preview)?.1.push(redirect.clone());
                    rightmost(&mut left)?.1.push(redirect);
                    self.build_connector(count + 1, left).await
                }
                _ => Err(Error::invalid(format!(
                    "Unavailable Bash connector: {chosen}"
                ))),
            }
        })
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
    let mut builder = Builder {
        decisions,
        context: compact_context(state),
        field,
        options,
        programs,
        arguments,
        paths,
        step: 0,
        preview: None,
        pending: None,
    };
    let tree = builder.build_root(plans).await?;
    decisions.throw_if_aborted()?;
    let source = render_bash_ast(&tree)?;
    if source.len() > options.max_bytes {
        return Err(Error::limit("Bash AST exceeds its source byte budget."));
    }
    validate_bash_source(&source, decisions.signal()).await?;
    builder.emit(source.clone(), true, None).await?;
    Ok(source)
}
