use std::collections::HashSet;

use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use jev_sdk::{Criteria, Error, Result, Signal};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::decision_context::{AstStateInput, PENDING, ast_decision_state};
use crate::decisions::{Decisions, State};
use crate::generation::{GenerateOptions, TextUpdate};
use crate::grid::{MAX_GRID_REQUEST_BYTES, compact_context, grid_cursor};
use crate::pattern::Pattern;
use crate::types::{AstProgress, Decoder, TextChange, TextProgress};
use crate::vocab;

const MAX_BLOCK_STATEMENTS: usize = 16;
const MAX_DEPTH: usize = 6;
static IDENTIFIER: Pattern = Pattern::new(r"^[A-Za-z_][A-Za-z_0-9]*$");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ValueType {
    String,
    Number,
    Bool,
    List,
    #[default]
    Unknown,
    Void,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
}

impl BinOp {
    pub fn token(self) -> &'static str {
        match self {
            Self::Add | Self::Concat => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Mod => "%",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    pub fn token(self) -> &'static str {
        match self {
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Expr {
    Hole,
    String {
        value: String,
    },
    Number {
        value: f64,
    },
    Bool {
        value: bool,
    },
    Name {
        id: String,
    },
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Compare {
        op: CmpOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Call {
        callee: String,
        args: Vec<Expr>,
    },
    List {
        items: Vec<Expr>,
    },
    Index {
        target: Box<Expr>,
        index: Box<Expr>,
    },
}

pub const PENDING_EXPR: Expr = Expr::Hole;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Stmt {
    Hole,
    Print {
        value: Expr,
    },
    Expr {
        value: Expr,
    },
    Assign {
        id: String,
        value: Expr,
        declare: bool,
        #[serde(rename = "type")]
        value_type: ValueType,
    },
    If {
        test: Expr,
        body: Vec<Stmt>,
        orelse: Vec<Stmt>,
    },
    While {
        test: Expr,
        body: Vec<Stmt>,
    },
    Range {
        id: String,
        start: Expr,
        stop: Expr,
        body: Vec<Stmt>,
    },
    Foreach {
        id: String,
        iterable: Expr,
        body: Vec<Stmt>,
        #[serde(rename = "type")]
        value_type: ValueType,
    },
    Return {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<Expr>,
    },
    Break,
    Continue,
    Function {
        id: String,
        params: Vec<String>,
        #[serde(rename = "paramTypes")]
        param_types: Vec<ValueType>,
        returns: ValueType,
        body: Vec<Stmt>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Program {
    pub body: Vec<Stmt>,
}

#[derive(Clone, Debug)]
pub struct Builtin {
    pub arity: Vec<usize>,
    pub returns: ValueType,
    pub params: Vec<ValueType>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SymbolKind {
    Variable,
    Parameter,
    Function,
    Builtin,
}

#[derive(Clone, Debug, Serialize)]
pub struct Symbol {
    pub kind: SymbolKind,
    #[serde(rename = "type")]
    pub value_type: ValueType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arity: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returns: Option<ValueType>,
    pub readonly: bool,
}

impl Symbol {
    fn variable(value_type: ValueType) -> Self {
        Self {
            kind: SymbolKind::Variable,
            value_type,
            arity: None,
            returns: None,
            readonly: false,
        }
    }
}

#[derive(Clone, Default)]
struct Scope {
    names: IndexMap<String, Symbol>,
    parent: Option<Box<Scope>>,
    in_function: bool,
    in_loop: bool,
}

impl Scope {
    fn child(&self, in_loop: bool) -> Self {
        Self {
            parent: Some(Box::new(self.clone())),
            in_function: self.in_function,
            in_loop,
            ..Self::default()
        }
    }

    fn table(&self, builtins: &IndexMap<String, Builtin>) -> IndexMap<String, Symbol> {
        let mut table = self.parent.as_ref().map_or_else(
            || {
                builtins
                    .iter()
                    .map(|(id, b)| {
                        (
                            id.clone(),
                            Symbol {
                                kind: SymbolKind::Builtin,
                                returns: Some(b.returns),
                                ..Symbol::variable(ValueType::Unknown)
                            },
                        )
                    })
                    .collect()
            },
            |parent| parent.table(builtins),
        );
        table.extend(self.names.clone());
        table
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Features {
    pub functions: bool,
    pub while_loop: bool,
    pub range: bool,
    pub foreach: bool,
    pub list: bool,
    pub index: bool,
    pub compare_strings: bool,
    pub concat: bool,
}

pub type Validator = for<'a> fn(&'a str, &'a Signal) -> BoxFuture<'a, Result<()>>;

#[derive(Clone)]
pub struct Dialect {
    pub id: &'static str,
    pub extensions: &'static [&'static str],
    pub languages: &'static [&'static str],
    pub name: &'static str,
    pub keywords: HashSet<String>,
    pub builtins: IndexMap<String, Builtin>,
    pub features: Features,
    pub typed: bool,
    pub render: fn(&Program) -> String,
    pub validate: Validator,
}

pub fn is_pending(id: &str) -> bool {
    id == PENDING
}

pub fn type_of(expr: &Expr, symbols: &IndexMap<String, Symbol>) -> ValueType {
    match expr {
        Expr::String { .. } => ValueType::String,
        Expr::Number { .. } => ValueType::Number,
        Expr::Bool { .. } | Expr::Compare { .. } => ValueType::Bool,
        Expr::List { .. } => ValueType::List,
        Expr::Binary { op, left, right } => {
            if *op == BinOp::Concat
                || type_of(left, symbols) == ValueType::String
                || type_of(right, symbols) == ValueType::String
            {
                ValueType::String
            } else {
                ValueType::Number
            }
        }
        Expr::Name { id } => symbols.get(id).map_or(ValueType::Unknown, |s| s.value_type),
        Expr::Call { callee, .. } => symbols
            .get(callee)
            .and_then(|s| s.returns)
            .filter(|t| *t != ValueType::Void)
            .unwrap_or_default(),
        Expr::Hole | Expr::Index { .. } => ValueType::Unknown,
    }
}

pub struct Vocab {
    pub identifiers: Vec<String>,
    pub strings: Vec<String>,
    pub numbers: Vec<f64>,
    pub words: Vec<String>,
}

pub fn vocabulary(objective: &str, keywords: &HashSet<String>) -> Vocab {
    let words = vocab::objective_words(objective);
    let seeds = [
        "message", "result", "value", "i", "n", "total", "count", "name", "items", "a", "b", "x",
        "y",
    ]
    .map(str::to_owned);
    let identifiers = vocab::identifier_candidates(&words, keywords, &seeds);
    let literals = vocab::quoted_literals(objective)
        .into_iter()
        .chain(vocab::phrase_literals(&words))
        .collect::<Vec<_>>();
    Vocab {
        identifiers,
        strings: vocab::string_candidates(&literals),
        numbers: vocab::number_candidates(objective),
        words,
    }
}

fn banned_productions(syntax: &[Value]) -> HashSet<String> {
    let mut banned = HashSet::new();
    for diagnostic in syntax {
        let message = diagnostic
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let expects = |token| {
            message.contains(&format!("'{token}' expected"))
                || message.contains(&format!("'{token}' or"))
        };
        if ["(", ")", ","].iter().any(|token| expects(token)) {
            banned.extend(["call", "list"].map(str::to_owned));
        }
        if ["{", "}"].iter().any(|token| expects(token)) {
            banned.extend(["if", "while", "range", "foreach", "function"].map(str::to_owned));
        }
    }
    banned
}

struct Builder<'a> {
    dialect: &'a Dialect,
    decisions: &'a Decisions,
    options: &'a GenerateOptions,
    field: &'a str,
    objective: String,
    context: State,
    vocab: Vocab,
    pieces: Vec<String>,
    program: Value,
    step: usize,
    syntax: Vec<Value>,
    reason: Option<String>,
    banned: HashSet<String>,
    return_types: Vec<ValueType>,
}

#[derive(Clone, Copy, Default)]
struct ExpressionContext<'a> {
    expect: Option<ValueType>,
    calls: usize,
    avoid: Option<&'a str>,
    nonzero: bool,
}

fn criteria(items: &[(&str, &str)]) -> Criteria {
    items
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

fn choices(items: &[String], prefix: &str) -> Criteria {
    items
        .iter()
        .enumerate()
        .map(|(i, value)| (format!("{prefix}{i}"), value.clone()))
        .collect()
}

fn selected_index(choice: &str, prefix: &str) -> Result<usize> {
    choice
        .strip_prefix(prefix)
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| Error::failed(format!("Invalid AST terminal: {choice}")))
}

impl Builder<'_> {
    fn render(&self) -> Result<String> {
        let program = serde_json::from_value(self.program.clone())
            .map_err(|error| Error::failed(error.to_string()))?;
        Ok((self.dialect.render)(&program))
    }

    fn set(&mut self, path: &str, value: Value) -> Result<()> {
        *self
            .program
            .pointer_mut(path)
            .ok_or_else(|| Error::failed(format!("Missing AST slot: {path}")))? = value;
        Ok(())
    }

    fn push(&mut self, path: &str, value: Value) -> Result<usize> {
        let array = self
            .program
            .pointer_mut(path)
            .and_then(Value::as_array_mut)
            .ok_or_else(|| Error::failed(format!("Missing AST block: {path}")))?;
        let index = array.len();
        array.push(value);
        Ok(index)
    }

    async fn emit(&self, text: String, ast: Option<AstProgress>) -> Result<()> {
        let progress = TextProgress {
            decoder: Decoder::Ast,
            step: self.step as u64,
            cursor: grid_cursor(&text),
            bytes: Some(text.len() as u64),
            ast,
            grid: None,
        };
        self.options
            .emit(TextUpdate {
                field: self.field.to_owned(),
                value: text.clone(),
                done: false,
                change: Some(TextChange::Replace { replace: text }),
                progress: Some(progress),
            })
            .await
    }

    async fn pick(
        &mut self,
        slot: &str,
        scope: &Scope,
        offered: Criteria,
        depth: usize,
    ) -> Result<String> {
        if self.decisions.signal().aborted() {
            return Err(Error::Cancelled {
                message: self.decisions.signal().reason().unwrap_or_default(),
            });
        }
        self.step += 1;
        if self.step > self.options.max_steps {
            return Err(Error::limit(format!(
                "{} AST production budget exhausted ({}).",
                self.dialect.name, self.options.max_steps
            )));
        }
        let allowed: Criteria = offered
            .iter()
            .filter(|(key, _)| !self.banned.contains(*key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let offered = if allowed.is_empty() { offered } else { allowed };
        let first = offered
            .keys()
            .next()
            .ok_or_else(|| {
                Error::failed(format!(
                    "No valid {} AST production for {slot}.",
                    self.dialect.name
                ))
            })?
            .clone();
        let preview = self.render()?;
        let instruction = format!(
            "Choose the next valid {} AST production for {slot}. The rendered source marks the slot being filled with {PENDING}. Satisfy the objective with the smallest sufficient program. Complete the current slot only; do not add unrequested behavior.",
            self.dialect.name
        );
        let table = scope.table(&self.dialect.builtins);
        let symbols = table.keys().cloned().collect::<Vec<_>>();
        let mut core = json!({ "field": self.field, "phase": "ast", "slot": slot, "symbols": symbols, "symbolTable": table, "language": self.dialect.id, "constraints": { "depth": depth, "maxDepth": MAX_DEPTH, "inFunction": scope.in_function, "inLoop": scope.in_loop, "remainingSteps": self.options.max_steps - self.step } }).as_object().cloned().unwrap_or_default();
        if !self.syntax.is_empty() {
            core.insert("syntax".into(), json!(self.syntax));
            if let Some(reason) = &self.reason {
                core.insert("reason".into(), json!(reason));
            }
        }
        let questions = json!({ "selection": { "type": "choice", "instructions": instruction, "criteria": offered } });
        let state = ast_decision_state(&AstStateInput {
            objective: &self.objective,
            context: &self.context,
            preview: &preview,
            core,
            questions: &questions,
            cap: MAX_GRID_REQUEST_BYTES,
        });
        let selected = if offered.len() == 1 {
            first
        } else {
            self.decisions
                .choose(&state, &instruction, &offered)
                .await?
        };
        self.emit(
            preview,
            Some(AstProgress {
                slot: slot.to_owned(),
                production: selected.clone(),
                symbols,
                ..AstProgress::default()
            }),
        )
        .await?;
        Ok(selected)
    }

    async fn terminal(&mut self, slot: &str, scope: &Scope, values: Vec<Value>) -> Result<Value> {
        let mut offered = values
            .iter()
            .enumerate()
            .map(|(i, value)| (format!("value_{i}"), value.to_string()))
            .collect::<Criteria>();
        if slot == "string" {
            offered.insert(
                "custom".into(),
                "Compose a different string from valid token choices.".into(),
            );
        }
        let selected = self.pick(slot, scope, offered, 0).await?;
        if selected != "custom" {
            return values
                .get(selected_index(&selected, "value_")?)
                .cloned()
                .ok_or_else(|| Error::failed("Invalid AST terminal index."));
        }
        let candidates = self
            .vocab
            .strings
            .iter()
            .chain(&self.pieces)
            .cloned()
            .collect::<Vec<_>>();
        let mut result = String::new();
        let mut last = String::new();
        let mut repeats = 0;
        for _ in 0..32 {
            let pieces = vocab::string_token_pieces(&result, &self.pieces, &candidates);
            let mut offered = pieces
                .iter()
                .enumerate()
                .map(|(i, value)| (format!("piece_{i}"), json!(value).to_string()))
                .collect::<Criteria>();
            offered.insert("end".into(), "This string is complete.".into());
            let selected = self
                .pick(
                    &format!("string_token:{}", json!(result)),
                    scope,
                    offered,
                    0,
                )
                .await?;
            if selected == "end" {
                return Ok(json!(result));
            }
            let piece = pieces
                .get(selected_index(&selected, "piece_")?)
                .ok_or_else(|| Error::failed("Invalid AST string piece."))?;
            repeats = if *piece == last { repeats + 1 } else { 1 };
            last.clone_from(piece);
            result.push_str(piece);
            if result.len() > 2000 {
                return Err(Error::limit("AST string exceeds its byte budget."));
            }
            if repeats >= 3 {
                return Ok(json!(result));
            }
        }
        Err(Error::limit("AST string token budget exhausted."))
    }

    async fn identifier(
        &mut self,
        slot: &str,
        scope: &Scope,
        exclude: &[String],
    ) -> Result<String> {
        let taken = exclude
            .iter()
            .chain(self.dialect.builtins.keys())
            .collect::<HashSet<_>>();
        let values = self
            .vocab
            .identifiers
            .iter()
            .filter(|id| !taken.contains(id))
            .map(|id| json!(id))
            .collect();
        let value = self.terminal(slot, scope, values).await?;
        let id = value.as_str().unwrap_or_default();
        if !IDENTIFIER.is_match(id)
            || self.dialect.keywords.contains(id)
            || taken.iter().any(|name| name.as_str() == id)
        {
            return Err(Error::failed(format!(
                "Invalid {} identifier: {id}",
                self.dialect.name
            )));
        }
        Ok(id.to_owned())
    }

    fn fits(&self, expected: Option<ValueType>, actual: ValueType) -> bool {
        expected.is_none_or(|expected| {
            expected == ValueType::Unknown
                || actual == expected
                || (!self.dialect.typed && actual == ValueType::Unknown)
        })
    }

    async fn call_to(&mut self, callable: &[String], scope: &Scope) -> Result<Value> {
        let selected = self
            .pick("callee", scope, choices(callable, "name_"), 0)
            .await?;
        let callee = callable
            .get(selected_index(&selected, "name_")?)
            .ok_or_else(|| Error::failed("Invalid AST callee."))?;
        Ok(json!({ "kind": "call", "callee": callee, "args": [] }))
    }

    async fn fill_call(
        &mut self,
        path: &str,
        symbol: &Symbol,
        scope: &Scope,
        depth: usize,
        calls: usize,
    ) -> Result<()> {
        let callee = self
            .program
            .pointer(&format!("{path}/callee"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let builtin = self.dialect.builtins.get(callee).cloned();
        let counts = symbol.arity.map_or_else(
            || {
                builtin
                    .as_ref()
                    .map_or_else(|| vec![0, 1, 2], |b| b.arity.clone())
            },
            |arity| vec![arity],
        );
        let count = if counts.len() == 1 {
            counts[0]
        } else {
            self.pick(
                "argument_count",
                scope,
                counts
                    .iter()
                    .map(|count| (count.to_string(), format!("{count} arguments.")))
                    .collect(),
                0,
            )
            .await?
            .parse::<usize>()
            .map_err(|error| Error::failed(error.to_string()))?
        };
        for i in 0..count {
            let param_type = if symbol.kind == SymbolKind::Builtin {
                builtin.as_ref().and_then(|b| b.params.get(i)).copied()
            } else {
                Some(ValueType::Number)
            };
            let expect = if self.dialect.typed {
                Some(param_type.unwrap_or(ValueType::Number))
            } else {
                param_type
            };
            self.push(&format!("{path}/args"), json!({ "kind": "hole" }))?;
            self.expression(
                &format!("{path}/args/{i}"),
                scope,
                depth + 1,
                &format!("argument_{i}"),
                ExpressionContext {
                    expect,
                    calls,
                    ..ExpressionContext::default()
                },
            )
            .await?;
        }
        Ok(())
    }

    fn expression<'a>(
        &'a mut self,
        path: &'a str,
        scope: &'a Scope,
        depth: usize,
        slot: &'a str,
        context: ExpressionContext<'a>,
    ) -> BoxFuture<'a, Result<Expr>> {
        Box::pin(async move {
            let symbols = scope.table(&self.dialect.builtins);
            let names = symbols
                .iter()
                .filter(|(id, s)| {
                    !matches!(s.kind, SymbolKind::Builtin | SymbolKind::Function)
                        && context.avoid != Some(id.as_str())
                        && self.fits(context.expect, s.value_type)
                })
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            let callable = symbols
                .iter()
                .filter(|(_, s)| {
                    matches!(s.kind, SymbolKind::Builtin | SymbolKind::Function)
                        && s.returns != Some(ValueType::Void)
                        && self.fits(context.expect, s.returns.unwrap_or_default())
                })
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            let mut offered = Criteria::new();
            if self.fits(context.expect, ValueType::String) {
                offered.insert("string".into(), "A literal string.".into());
            }
            if self.fits(context.expect, ValueType::Number) {
                offered.insert("number".into(), "A numeric literal.".into());
            }
            if self.fits(context.expect, ValueType::Bool) {
                offered.insert("boolean".into(), "A boolean literal.".into());
            }
            if !names.is_empty() {
                offered.insert(
                    "name".into(),
                    "Reference an already defined variable or parameter.".into(),
                );
            }
            if depth < MAX_DEPTH && self.fits(context.expect, ValueType::Number) {
                offered.insert(
                    "binary".into(),
                    "Combine two numeric expressions with arithmetic.".into(),
                );
            }
            if depth < MAX_DEPTH
                && self.dialect.features.concat
                && self.fits(context.expect, ValueType::String)
            {
                offered.insert("concat".into(), "Join two strings.".into());
            }
            if depth < MAX_DEPTH && self.fits(context.expect, ValueType::Bool) {
                offered.insert("compare".into(), "Compare two expressions.".into());
            }
            if depth < MAX_DEPTH && context.calls < 2 && !callable.is_empty() {
                offered.insert("call".into(), "Call a function with arguments.".into());
            }
            if self.dialect.features.list
                && self.fits(context.expect, ValueType::List)
                && (context.expect == Some(ValueType::List)
                    || (depth < MAX_DEPTH
                        && !slot.starts_with("element_")
                        && !slot.starts_with("argument_")))
            {
                offered.insert("list".into(), "A list of expressions.".into());
            }
            if depth < MAX_DEPTH && self.dialect.features.index && !self.dialect.typed {
                offered.insert("index".into(), "Index a defined list.".into());
            }
            if offered.is_empty() {
                return Err(Error::failed(format!(
                    "No {} expression can produce a {:?} here.",
                    self.dialect.name, context.expect
                )));
            }
            let production = self.pick(slot, scope, offered, depth).await?;
            let node = match production.as_str() {
                "string" => {
                    let value = self
                        .terminal(
                            "string",
                            scope,
                            self.vocab
                                .strings
                                .iter()
                                .map(|value| json!(value))
                                .collect(),
                        )
                        .await?;
                    json!({ "kind": "string", "value": value })
                }
                "number" => {
                    let values = self
                        .vocab
                        .numbers
                        .iter()
                        .filter(|n| !context.nonzero || **n != 0.0)
                        .map(|value| json!(value))
                        .collect();
                    let value = self.terminal("number", scope, values).await?;
                    json!({ "kind": "number", "value": value })
                }
                "boolean" => {
                    let value = self
                        .pick(
                            "singleton",
                            scope,
                            criteria(&[("true", "true"), ("false", "false")]),
                            0,
                        )
                        .await?
                        == "true";
                    json!({ "kind": "bool", "value": value })
                }
                "name" => {
                    let selected = self
                        .pick("reference", scope, choices(&names, "name_"), 0)
                        .await?;
                    json!({ "kind": "name", "id": names[selected_index(&selected, "name_")?] })
                }
                "call" => {
                    let call = self.call_to(&callable, scope).await?;
                    let symbol = symbols[call["callee"].as_str().unwrap_or_default()].clone();
                    self.set(path, call)?;
                    self.fill_call(path, &symbol, scope, depth, context.calls + 1)
                        .await?;
                    self.program.pointer(path).cloned().unwrap_or_default()
                }
                "binary" | "compare" | "concat" => {
                    let op = match production.as_str() {
                        "binary" => {
                            self.pick(
                                "operator",
                                scope,
                                criteria(&[
                                    ("add", "addition +"),
                                    ("sub", "subtraction -"),
                                    ("mul", "multiplication *"),
                                    ("div", "division /"),
                                    ("mod", "remainder %"),
                                ]),
                                0,
                            )
                            .await?
                        }
                        "compare" => {
                            self.pick(
                                "operator",
                                scope,
                                criteria(&[
                                    ("eq", "equal"),
                                    ("ne", "not equal"),
                                    ("lt", "less than"),
                                    ("le", "less or equal"),
                                    ("gt", "greater than"),
                                    ("ge", "greater or equal"),
                                ]),
                                0,
                            )
                            .await?
                        }
                        _ => "concat".into(),
                    };
                    self.set(path, json!({ "kind": if production == "compare" { "compare" } else { "binary" }, "op": op, "left": { "kind": "hole" }, "right": { "kind": "hole" } }))?;
                    let operand = match production.as_str() {
                        "concat" => Some(ValueType::String),
                        "binary" => Some(ValueType::Number),
                        _ if self.dialect.typed => Some(ValueType::Number),
                        _ => None,
                    };
                    let left = self
                        .expression(
                            &format!("{path}/left"),
                            scope,
                            depth + 1,
                            "left",
                            ExpressionContext {
                                expect: operand,
                                calls: context.calls,
                                ..ExpressionContext::default()
                            },
                        )
                        .await?;
                    let right_type = if production == "compare" && !self.dialect.typed {
                        Some(if self.dialect.features.compare_strings {
                            type_of(&left, &symbols)
                        } else {
                            ValueType::Number
                        })
                    } else {
                        operand
                    };
                    self.expression(
                        &format!("{path}/right"),
                        scope,
                        depth + 1,
                        "right",
                        ExpressionContext {
                            expect: right_type.filter(|t| *t != ValueType::Unknown),
                            calls: context.calls,
                            nonzero: op == "div" || op == "mod",
                            ..ExpressionContext::default()
                        },
                    )
                    .await?;
                    self.program.pointer(path).cloned().unwrap_or_default()
                }
                "list" => {
                    self.set(path, json!({ "kind": "list", "items": [] }))?;
                    let count = self
                        .pick(
                            "element_count",
                            scope,
                            criteria(&[
                                ("0", "Empty list."),
                                ("1", "One element."),
                                ("2", "Two elements."),
                                ("3", "Three elements."),
                            ]),
                            0,
                        )
                        .await?
                        .parse::<usize>()
                        .map_err(|error| Error::failed(error.to_string()))?;
                    let mut item_type = None;
                    for i in 0..count {
                        self.push(&format!("{path}/items"), json!({ "kind": "hole" }))?;
                        let item = self
                            .expression(
                                &format!("{path}/items/{i}"),
                                scope,
                                depth + 1,
                                &format!("element_{i}"),
                                ExpressionContext {
                                    expect: item_type,
                                    calls: context.calls,
                                    ..ExpressionContext::default()
                                },
                            )
                            .await?;
                        if item_type.is_none() {
                            item_type =
                                Some(type_of(&item, &symbols)).filter(|t| *t != ValueType::Unknown);
                        }
                    }
                    self.program.pointer(path).cloned().unwrap_or_default()
                }
                _ => {
                    self.set(path, json!({ "kind": "index", "target": { "kind": "hole" }, "index": { "kind": "hole" } }))?;
                    for (key, slot, expect) in [
                        ("target", "object", ValueType::List),
                        ("index", "index", ValueType::Number),
                    ] {
                        self.expression(
                            &format!("{path}/{key}"),
                            scope,
                            depth + 1,
                            slot,
                            ExpressionContext {
                                expect: Some(expect),
                                calls: context.calls,
                                ..ExpressionContext::default()
                            },
                        )
                        .await?;
                    }
                    self.program.pointer(path).cloned().unwrap_or_default()
                }
            };
            self.set(path, node.clone())?;
            serde_json::from_value(node).map_err(|error| Error::failed(error.to_string()))
        })
    }

    fn block<'a>(
        &'a mut self,
        path: &'a str,
        scope: &'a mut Scope,
        depth: usize,
        slot: &'a str,
    ) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let mut duplicates = 0;
            while self
                .program
                .pointer(path)
                .and_then(Value::as_array)
                .is_some_and(|body| body.len() < MAX_BLOCK_STATEMENTS)
            {
                let symbols = scope.table(&self.dialect.builtins);
                let mut offered = criteria(&[
                    ("print", "Print an expression on its own line."),
                    ("assign", "Assign a value to a variable."),
                ]);
                if symbols.values().any(|s| {
                    s.kind == SymbolKind::Function
                        || (s.kind == SymbolKind::Builtin && s.returns == Some(ValueType::Void))
                }) {
                    offered.insert("expr".into(), "Call a function for its effect.".into());
                }
                if self
                    .program
                    .pointer(path)
                    .and_then(Value::as_array)
                    .is_some_and(|body| !body.is_empty())
                    || (slot == "module_body" && self.options.allow_empty)
                {
                    offered.insert(
                        "finish".into(),
                        "This block satisfies its required behavior; finish it now.".into(),
                    );
                }
                if scope.in_function {
                    offered.insert("return".into(), "Return a value from this function.".into());
                }
                if scope.in_loop {
                    offered.extend(criteria(&[
                        ("break", "Break from the enclosing loop."),
                        ("continue", "Continue the enclosing loop."),
                    ]));
                }
                if depth < MAX_DEPTH {
                    offered.insert("if".into(), "Conditional statement.".into());
                    if self.dialect.features.range {
                        offered.insert(
                            "range".into(),
                            "Count from a start number up to, but not including, a stop number."
                                .into(),
                        );
                    }
                    if self.dialect.features.foreach && !self.dialect.typed {
                        offered.insert("foreach".into(), "Loop over the items of a list.".into());
                    }
                    if self.dialect.features.while_loop {
                        offered.insert("while".into(), "While loop.".into());
                    }
                    if self.dialect.features.functions && slot == "module_body" {
                        offered.insert("function".into(), "Define a named function.".into());
                    }
                }
                let production = self.pick(slot, scope, offered, depth).await?;
                if production == "finish" {
                    return Ok(false);
                }
                let at = self.push(path, json!({ "kind": "hole" }))?;
                let node = format!("{path}/{at}");
                match production.as_str() {
                    "print" | "expr" => {
                        self.set(
                            &node,
                            json!({ "kind": production, "value": { "kind": "hole" } }),
                        )?;
                        let value_path = format!("{node}/value");
                        if production == "expr" {
                            let callable = symbols
                                .iter()
                                .filter(|(_, s)| {
                                    s.kind == SymbolKind::Function
                                        || (s.kind == SymbolKind::Builtin
                                            && s.returns == Some(ValueType::Void))
                                })
                                .map(|(id, _)| id.clone())
                                .collect::<Vec<_>>();
                            let call = self.call_to(&callable, scope).await?;
                            let symbol =
                                symbols[call["callee"].as_str().unwrap_or_default()].clone();
                            self.set(&value_path, call)?;
                            self.fill_call(&value_path, &symbol, scope, depth, 1)
                                .await?;
                        } else {
                            self.expression(
                                &value_path,
                                scope,
                                depth + 1,
                                "printed",
                                ExpressionContext::default(),
                            )
                            .await?;
                        }
                    }
                    "assign" => {
                        let existing = symbols
                            .iter()
                            .filter(|(_, s)| s.kind == SymbolKind::Variable && !s.readonly)
                            .map(|(id, _)| id.clone())
                            .collect::<Vec<_>>();
                        let mut offered = criteria(&[("new", "Declare a new variable.")]);
                        offered.extend(
                            existing
                                .iter()
                                .enumerate()
                                .map(|(i, id)| (format!("name_{i}"), format!("Reassign {id}."))),
                        );
                        let target = if existing.is_empty() {
                            "new".into()
                        } else {
                            self.pick("assignment_target", scope, offered, 0).await?
                        };
                        let declare = target == "new";
                        let id = if declare {
                            self.identifier(
                                "assignment_name",
                                scope,
                                &symbols.keys().cloned().collect::<Vec<_>>(),
                            )
                            .await?
                        } else {
                            existing[selected_index(&target, "name_")?].clone()
                        };
                        let value_type = if declare {
                            ValueType::Unknown
                        } else {
                            symbols[&id].value_type
                        };
                        self.set(&node, json!({ "kind": "assign", "id": id, "value": { "kind": "hole" }, "declare": declare, "type": value_type }))?;
                        let value = self
                            .expression(
                                &format!("{node}/value"),
                                scope,
                                depth + 1,
                                "value",
                                ExpressionContext {
                                    expect: Some(value_type).filter(|t| *t != ValueType::Unknown),
                                    avoid: if declare { None } else { Some(&id) },
                                    ..ExpressionContext::default()
                                },
                            )
                            .await?;
                        let value_type = type_of(&value, &symbols);
                        self.set(&format!("{node}/type"), json!(value_type))?;
                        if self.dialect.typed && value_type == ValueType::Unknown {
                            return Err(Error::failed(format!(
                                "{} cannot infer the type of {id}.",
                                self.dialect.name
                            )));
                        }
                        if declare {
                            scope.names.insert(id, Symbol::variable(value_type));
                        }
                    }
                    "return" => {
                        self.set(
                            &node,
                            json!({ "kind": "return", "value": { "kind": "hole" } }),
                        )?;
                        let expect = self.dialect.typed.then(|| {
                            self.return_types
                                .first()
                                .copied()
                                .unwrap_or(ValueType::Number)
                        });
                        let value = self
                            .expression(
                                &format!("{node}/value"),
                                scope,
                                depth + 1,
                                "returned",
                                ExpressionContext {
                                    expect,
                                    ..ExpressionContext::default()
                                },
                            )
                            .await?;
                        let value_type = type_of(&value, &symbols);
                        if !self.return_types.contains(&value_type) {
                            self.return_types.push(value_type);
                        }
                        return Ok(true);
                    }
                    "break" | "continue" => {
                        self.set(&node, json!({ "kind": production }))?;
                        return Ok(true);
                    }
                    "function" => {
                        let id = self
                            .identifier(
                                "function_name",
                                scope,
                                &symbols.keys().cloned().collect::<Vec<_>>(),
                            )
                            .await?;
                        self.set(&node, json!({ "kind": "function", "id": id, "params": [], "paramTypes": [], "returns": "void", "body": [] }))?;
                        let count = self
                            .pick(
                                "parameter_count",
                                scope,
                                criteria(&[
                                    ("0", "No parameters."),
                                    ("1", "One parameter."),
                                    ("2", "Two parameters."),
                                    ("3", "Three parameters."),
                                ]),
                                0,
                            )
                            .await?
                            .parse::<usize>()
                            .map_err(|error| Error::failed(error.to_string()))?;
                        let globals = Scope {
                            names: scope
                                .names
                                .iter()
                                .filter(|(_, s)| s.kind == SymbolKind::Function)
                                .map(|(id, s)| (id.clone(), s.clone()))
                                .collect(),
                            ..Scope::default()
                        };
                        let mut child = Scope {
                            parent: Some(Box::new(globals)),
                            in_function: true,
                            ..Scope::default()
                        };
                        let mut params = Vec::new();
                        for i in 0..count {
                            let exclude = params
                                .iter()
                                .chain(symbols.keys())
                                .cloned()
                                .collect::<Vec<_>>();
                            let param = self
                                .identifier(&format!("parameter_{i}"), &child, &exclude)
                                .await?;
                            let value_type = if self.dialect.typed {
                                ValueType::Number
                            } else {
                                ValueType::Unknown
                            };
                            self.push(&format!("{node}/params"), json!(param))?;
                            self.push(&format!("{node}/paramTypes"), json!(value_type))?;
                            child.names.insert(
                                param.clone(),
                                Symbol {
                                    kind: SymbolKind::Parameter,
                                    ..Symbol::variable(value_type)
                                },
                            );
                            params.push(param);
                        }
                        self.return_types.clear();
                        let ended = self
                            .block(
                                &format!("{node}/body"),
                                &mut child,
                                depth + 1,
                                "function_body",
                            )
                            .await?;
                        let returns = self
                            .return_types
                            .first()
                            .copied()
                            .unwrap_or(ValueType::Void);
                        self.set(&format!("{node}/returns"), json!(returns))?;
                        if returns != ValueType::Void && !ended {
                            let value = match returns {
                                ValueType::String => json!({ "kind": "string", "value": "" }),
                                ValueType::Bool => json!({ "kind": "bool", "value": false }),
                                _ => json!({ "kind": "number", "value": 0 }),
                            };
                            self.push(
                                &format!("{node}/body"),
                                json!({ "kind": "return", "value": value }),
                            )?;
                        }
                        scope.names.insert(
                            id,
                            Symbol {
                                kind: SymbolKind::Function,
                                arity: Some(count),
                                returns: Some(returns),
                                ..Symbol::variable(ValueType::Unknown)
                            },
                        );
                    }
                    "range" | "foreach" => {
                        let id = self
                            .identifier(
                                "loop_variable",
                                scope,
                                &symbols.keys().cloned().collect::<Vec<_>>(),
                            )
                            .await?;
                        let mut child = scope.child(true);
                        let value_type = if production == "range" {
                            ValueType::Number
                        } else {
                            ValueType::Unknown
                        };
                        child.names.insert(
                            id.clone(),
                            Symbol {
                                readonly: true,
                                ..Symbol::variable(value_type)
                            },
                        );
                        if production == "range" {
                            self.set(&node, json!({ "kind": "range", "id": id, "start": { "kind": "hole" }, "stop": { "kind": "hole" }, "body": [] }))?;
                            for key in ["start", "stop"] {
                                self.expression(
                                    &format!("{node}/{key}"),
                                    scope,
                                    depth + 1,
                                    key,
                                    ExpressionContext {
                                        expect: Some(ValueType::Number),
                                        ..ExpressionContext::default()
                                    },
                                )
                                .await?;
                            }
                        } else {
                            self.set(&node, json!({ "kind": "foreach", "id": id, "iterable": { "kind": "hole" }, "body": [], "type": "unknown" }))?;
                            self.expression(
                                &format!("{node}/iterable"),
                                scope,
                                depth + 1,
                                "iterable",
                                ExpressionContext {
                                    expect: Some(ValueType::List),
                                    ..ExpressionContext::default()
                                },
                            )
                            .await?;
                        }
                        self.block(&format!("{node}/body"), &mut child, depth + 1, "loop_body")
                            .await?;
                    }
                    _ => {
                        let is_if = production == "if";
                        self.set(&node, if is_if { json!({ "kind": "if", "test": { "kind": "hole" }, "body": [], "orelse": [] }) } else { json!({ "kind": "while", "test": { "kind": "hole" }, "body": [] }) })?;
                        self.expression(
                            &format!("{node}/test"),
                            scope,
                            depth + 1,
                            "condition",
                            ExpressionContext {
                                expect: Some(ValueType::Bool),
                                ..ExpressionContext::default()
                            },
                        )
                        .await?;
                        let mut child = scope.child(!is_if || scope.in_loop);
                        let ended = self
                            .block(
                                &format!("{node}/body"),
                                &mut child,
                                depth + 1,
                                if is_if { "if_body" } else { "loop_body" },
                            )
                            .await?;
                        if is_if
                            && self
                                .pick(
                                    "else_branch",
                                    scope,
                                    criteria(&[
                                        ("no", "No else branch is required."),
                                        ("yes", "Add an else branch."),
                                    ]),
                                    0,
                                )
                                .await?
                                == "yes"
                        {
                            let mut child = scope.child(scope.in_loop);
                            if self
                                .block(
                                    &format!("{node}/orelse"),
                                    &mut child,
                                    depth + 1,
                                    "else_body",
                                )
                                .await?
                                && ended
                            {
                                return Ok(true);
                            }
                        }
                    }
                }
                if at > 0
                    && self.program.pointer(&node)
                        == self.program.pointer(&format!("{path}/{}", at - 1))
                {
                    if let Some(body) = self.program.pointer_mut(path).and_then(Value::as_array_mut)
                    {
                        body.remove(at);
                    }
                    duplicates += 1;
                    if duplicates >= 2 {
                        return Ok(false);
                    }
                }
            }
            Ok(false)
        })
    }
}

pub async fn generate_program(
    dialect: &Dialect,
    decisions: &Decisions,
    state: &State,
    field: &str,
    options: &GenerateOptions,
) -> Result<String> {
    let task = state.get("task");
    let mut objectives = vec![
        task.and_then(|task| task.get("prompt"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    ];
    if let Some(updates) = task
        .and_then(|task| task.get("updates"))
        .and_then(Value::as_array)
    {
        objectives.extend(updates.iter().filter_map(Value::as_str).map(str::to_owned));
    }
    let objective = objectives.join("\n");
    let vocab = vocabulary(&objective, &dialect.keywords);
    let pieces = vocab::string_pieces(&objective, &vocab.words, &vocab.identifiers);
    let syntax = state
        .get("generation")
        .and_then(|hint| hint.get("syntax"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let banned = banned_productions(&syntax);
    let reason = state
        .get("generation")
        .and_then(|hint| hint.get("reason"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut builder = Builder {
        dialect,
        decisions,
        options,
        field,
        objective,
        context: compact_context(state),
        vocab,
        pieces,
        program: json!({ "body": [] }),
        step: 0,
        syntax,
        reason,
        banned,
        return_types: Vec::new(),
    };
    builder
        .block("/body", &mut Scope::default(), 0, "module_body")
        .await?;
    let source = builder.render()?;
    builder.emit(source.clone(), None).await?;
    Ok(source)
}

pub fn group(expr: &Expr, text: String) -> String {
    if matches!(expr, Expr::Binary { .. } | Expr::Compare { .. }) {
        format!("({text})")
    } else {
        text
    }
}

pub fn escape_double_quoted(value: &str) -> String {
    json!(value).to_string()
}

pub struct ExprSyntax {
    pub list: fn(Vec<String>) -> String,
    pub string: fn(&str) -> String,
    pub bin: fn(BinOp) -> &'static str,
    pub cmp: fn(CmpOp) -> &'static str,
    pub index: Option<fn(&Expr, &Expr, &ExprSyntax) -> String>,
}

impl ExprSyntax {
    pub fn new(list: fn(Vec<String>) -> String) -> Self {
        Self {
            list,
            string: escape_double_quoted,
            bin: BinOp::token,
            cmp: CmpOp::token,
            index: None,
        }
    }
}

pub fn expr_renderer(expr: &Expr, syntax: &ExprSyntax) -> String {
    let render = |expr| expr_renderer(expr, syntax);
    match expr {
        Expr::Hole => PENDING.to_owned(),
        Expr::String { value } => (syntax.string)(value),
        Expr::Number { value } => {
            if *value < 0.0 {
                format!("({value})")
            } else {
                value.to_string()
            }
        }
        Expr::Bool { value } => value.to_string(),
        Expr::Name { id } => id.clone(),
        Expr::Binary { op, left, right } => format!(
            "{} {} {}",
            group(left, render(left)),
            (syntax.bin)(*op),
            group(right, render(right))
        ),
        Expr::Compare { op, left, right } => format!(
            "{} {} {}",
            group(left, render(left)),
            (syntax.cmp)(*op),
            group(right, render(right))
        ),
        Expr::Call { callee, args } => format!(
            "{callee}({})",
            args.iter().map(render).collect::<Vec<_>>().join(", ")
        ),
        Expr::List { items } => (syntax.list)(items.iter().map(render).collect()),
        Expr::Index { target, index } => syntax.index.map_or_else(
            || format!("{}[{}]", render(target), render(index)),
            |indexer| indexer(target, index, syntax),
        ),
    }
}

pub fn has_hole(expr: &Expr) -> bool {
    match expr {
        Expr::Hole => true,
        Expr::Binary { left, right, .. } | Expr::Compare { left, right, .. } => {
            has_hole(left) || has_hole(right)
        }
        Expr::Call { args, .. } => args.iter().any(has_hole),
        Expr::List { items } => items.iter().any(has_hole),
        Expr::Index { target, index } => has_hole(target) || has_hole(index),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vocabulary_and_retry_bans_follow_the_task() {
        let vocab = vocabulary(
            "Print \"Hello, world!\" 42 for total.",
            &HashSet::from(["for".into()]),
        );
        assert!(vocab.strings.contains(&"Hello, world!".into()));
        assert!(vocab.numbers.contains(&42.0));
        assert!(!vocab.identifiers.contains(&"for".into()));
        assert!(vocab.identifiers.contains(&"total".into()));
        assert_eq!(
            banned_productions(&[json!({"message": "'(' expected"})]),
            HashSet::from(["call".into(), "list".into()])
        );
        assert!(
            banned_productions(&[
                json!({"message": 4}),
                json!({"message": "Unexpected token"})
            ])
            .is_empty()
        );
    }

    #[test]
    fn expressions_preserve_types_grouping_and_holes() {
        let expr: Expr = serde_json::from_value(json!({ "kind": "binary", "op": "mul", "left": { "kind": "binary", "op": "add", "left": { "kind": "number", "value": 1 }, "right": { "kind": "number", "value": -2 } }, "right": { "kind": "hole" } })).unwrap();
        assert_eq!(type_of(&expr, &IndexMap::new()), ValueType::Number);
        assert!(has_hole(&expr));
        assert_eq!(
            expr_renderer(
                &expr,
                &ExprSyntax::new(|items| format!("[{}]", items.join(", ")))
            ),
            "(1 + (-2)) * __jev_pending__"
        );
        assert_eq!(escape_double_quoted("a\n\"b"), "\"a\\n\\\"b\"");
        assert!(is_pending(PENDING));
    }
}
