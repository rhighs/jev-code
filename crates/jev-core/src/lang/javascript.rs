use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

use crate::decision_context::PENDING;
use crate::error::{Error, Result};
use crate::signal::Signal;

use super::core::{
    self, Builtin, CmpOp, Dialect, Expr, ExprSyntax, Features, Program, Stmt, ValueType,
};

fn annotate(typed: bool, value_type: ValueType) -> &'static str {
    if !typed {
        return "";
    }
    match value_type {
        ValueType::String => ": string",
        ValueType::Number => ": number",
        ValueType::Bool => ": boolean",
        _ => "",
    }
}

pub fn expr(value: &Expr) -> String {
    let mut syntax = ExprSyntax::new(|items| format!("[{}]", items.join(", ")));
    syntax.cmp = |op| match op {
        CmpOp::Eq => "===",
        CmpOp::Ne => "!==",
        _ => op.token(),
    };
    core::expr_renderer(value, &syntax)
}

fn inner(body: &[Stmt], indent: &str, typed: bool) -> Vec<String> {
    let next = format!("{indent}  ");
    if body.is_empty() {
        vec![format!("{next}{PENDING};")]
    } else {
        body.iter()
            .flat_map(|stmt| statement(stmt, &next, typed))
            .collect()
    }
}

fn statement(stmt: &Stmt, indent: &str, typed: bool) -> Vec<String> {
    match stmt {
        Stmt::Hole => vec![format!("{indent}{PENDING};")],
        Stmt::Print { value } => vec![format!("{indent}console.log({});", expr(value))],
        Stmt::Expr { value } => vec![format!("{indent}{};", expr(value))],
        Stmt::Assign {
            id,
            value,
            declare,
            value_type,
        } => vec![format!(
            "{indent}{}{id}{} = {};",
            if *declare { "let " } else { "" },
            annotate(typed && *declare, *value_type),
            expr(value)
        )],
        Stmt::If { test, body, orelse } => {
            let mut lines = vec![format!("{indent}if ({}) {{", expr(test))];
            lines.extend(inner(body, indent, typed));
            if !orelse.is_empty() {
                lines.push(format!("{indent}}} else {{"));
                lines.extend(inner(orelse, indent, typed));
            }
            lines.push(format!("{indent}}}"));
            lines
        }
        Stmt::While { test, body } => {
            let mut lines = vec![format!("{indent}while ({}) {{", expr(test))];
            lines.extend(inner(body, indent, typed));
            lines.push(format!("{indent}}}"));
            lines
        }
        Stmt::Range {
            id,
            start,
            stop,
            body,
        } => {
            let mut lines = vec![format!(
                "{indent}for (let {id} = {}; {id} < {}; {id}++) {{",
                expr(start),
                expr(stop)
            )];
            lines.extend(inner(body, indent, typed));
            lines.push(format!("{indent}}}"));
            lines
        }
        Stmt::Foreach {
            id, iterable, body, ..
        } => {
            let mut lines = vec![format!("{indent}for (const {id} of {}) {{", expr(iterable))];
            lines.extend(inner(body, indent, typed));
            lines.push(format!("{indent}}}"));
            lines
        }
        Stmt::Return { value } => vec![format!(
            "{indent}return{};",
            value
                .as_ref()
                .map_or_else(String::new, |value| format!(" {}", expr(value)))
        )],
        Stmt::Break => vec![format!("{indent}break;")],
        Stmt::Continue => vec![format!("{indent}continue;")],
        Stmt::Function {
            id,
            params,
            param_types,
            returns,
            body,
        } => {
            let params = params
                .iter()
                .enumerate()
                .map(|(i, param)| {
                    format!(
                        "{param}{}",
                        annotate(typed, param_types.get(i).copied().unwrap_or_default())
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let mut lines = vec![format!(
                "{indent}function {id}({params}){} {{",
                annotate(typed, *returns)
            )];
            lines.extend(inner(body, indent, typed));
            lines.push(format!("{indent}}}"));
            lines
        }
    }
}

fn render(program: &Program, typed: bool) -> String {
    let lines = program
        .body
        .iter()
        .flat_map(|stmt| statement(stmt, "", typed))
        .collect::<Vec<_>>();
    if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    }
}

pub fn render_javascript(program: &Program) -> String {
    render(program, false)
}

pub fn render_typescript(program: &Program) -> String {
    render(program, true)
}

fn validate<'a>(source: &'a str, signal: &'a Signal, typed: bool) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
        if signal.aborted() {
            return Err(Error::Cancelled {
                message: signal.reason().unwrap_or_default(),
            });
        }
        let source = source.to_owned();
        tokio::task::spawn_blocking(move || {
            let allocator = Allocator::default();
            let source_type = if typed {
                SourceType::ts()
            } else {
                SourceType::mjs()
            };
            let parsed = Parser::new(&allocator, &source, source_type).parse();
            if parsed.errors.is_empty() {
                Ok(())
            } else {
                Err(Error::failed(
                    parsed
                        .errors
                        .iter()
                        .map(|error| error.to_string())
                        .collect::<Vec<_>>()
                        .join("\n"),
                ))
            }
        })
        .await
        .map_err(|error| Error::failed(error.to_string()))?
    })
}

fn validate_javascript<'a>(source: &'a str, signal: &'a Signal) -> BoxFuture<'a, Result<()>> {
    validate(source, signal, false)
}

fn validate_typescript<'a>(source: &'a str, signal: &'a Signal) -> BoxFuture<'a, Result<()>> {
    validate(source, signal, true)
}

fn dialect(typed: bool) -> Dialect {
    let builtin = |arity, returns, params| Builtin {
        arity: vec![arity],
        returns,
        params,
    };
    Dialect {
        id: if typed { "typescript" } else { "javascript" },
        name: if typed { "TypeScript" } else { "JavaScript" },
        extensions: if typed { &[".ts", ".tsx", ".mts", ".cts"] } else { &[".js", ".mjs", ".cjs", ".jsx"] },
        languages: if typed { &["typescript", "ts"] } else { &["javascript", "js", "node"] },
        keywords: "break case catch class const continue debugger default delete do else enum export extends false finally for function if import in instanceof new null return super switch this throw true try typeof var void while with yield let static implements interface package private protected public await async of undefined NaN Infinity".split_whitespace().map(str::to_owned).collect(),
        builtins: IndexMap::from([
            ("String".into(), builtin(1, ValueType::String, vec![])),
            ("Number".into(), builtin(1, ValueType::Number, vec![])),
            ("Math.floor".into(), builtin(1, ValueType::Number, vec![ValueType::Number])),
            ("Math.abs".into(), builtin(1, ValueType::Number, vec![ValueType::Number])),
            ("Math.max".into(), builtin(2, ValueType::Number, vec![ValueType::Number, ValueType::Number])),
            ("Math.min".into(), builtin(2, ValueType::Number, vec![ValueType::Number, ValueType::Number])),
        ]),
        features: Features { functions: true, while_loop: true, range: true, foreach: true, list: true, index: true, compare_strings: true, concat: true },
        typed: false,
        render: if typed { render_typescript } else { render_javascript },
        validate: if typed { validate_typescript } else { validate_javascript },
    }
}

pub fn javascript_dialect() -> Dialect {
    dialect(false)
}

pub fn typescript_dialect() -> Dialect {
    dialect(true)
}
