use std::collections::HashSet;
use std::time::Duration;

use indexmap::IndexMap;

use futures_util::future::BoxFuture;
use jev_sdk::Signal;

use crate::decision_context::PENDING;

use super::core::{self, Dialect, Expr, ExprSyntax, Features, Program, Stmt, ValueType};
use super::toolchain::{self, ToolRun};

fn value_type(value: ValueType) -> &'static str {
    match value {
        ValueType::Number => "i64",
        ValueType::String => "&str",
        ValueType::Bool => "bool",
        _ => "",
    }
}

fn annotate(value: ValueType) -> String {
    let name = value_type(value);
    if name.is_empty() {
        String::new()
    } else {
        format!(": {name}")
    }
}

fn expr(value: &Expr) -> String {
    core::expr_renderer(
        value,
        &ExprSyntax::new(|items| format!("vec![{}]", items.join(", "))),
    )
}

fn inner(body: &[Stmt], indent: &str) -> Vec<String> {
    let indent = format!("{indent}  ");
    if body.is_empty() {
        vec![format!("{indent}{PENDING};")]
    } else {
        body.iter()
            .flat_map(|stmt| statement(stmt, &indent))
            .collect()
    }
}

fn statement(stmt: &Stmt, indent: &str) -> Vec<String> {
    match stmt {
        Stmt::Hole => vec![format!("{indent}{PENDING};")],
        Stmt::Print { value } => vec![format!("{indent}println!(\"{{}}\", {});", expr(value))],
        Stmt::Expr { value } => vec![format!("{indent}{};", expr(value))],
        Stmt::Assign {
            id,
            value,
            declare,
            value_type,
        } => {
            let target = if *declare {
                format!("let mut {id}{}", annotate(*value_type))
            } else {
                id.clone()
            };
            vec![format!("{indent}{target} = {};", expr(value))]
        }
        Stmt::If { test, body, orelse } => {
            let mut lines = vec![format!("{indent}if {} {{", expr(test))];
            lines.extend(inner(body, indent));
            if !orelse.is_empty() {
                lines.push(format!("{indent}}} else {{"));
                lines.extend(inner(orelse, indent));
            }
            lines.push(format!("{indent}}}"));
            lines
        }
        Stmt::While { test, body } => {
            let mut lines = vec![format!("{indent}while {} {{", expr(test))];
            lines.extend(inner(body, indent));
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
                "{indent}for {id} in {}..{} {{",
                expr(start),
                expr(stop)
            )];
            lines.extend(inner(body, indent));
            lines.push(format!("{indent}}}"));
            lines
        }
        Stmt::Foreach {
            id, iterable, body, ..
        } => {
            let mut lines = vec![format!("{indent}for {id} in {} {{", expr(iterable))];
            lines.extend(inner(body, indent));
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
                .map(|(i, p)| {
                    format!(
                        "{p}{}",
                        annotate(param_types.get(i).copied().unwrap_or(ValueType::Unknown))
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let result = if *returns == ValueType::Void {
                String::new()
            } else {
                format!(" -> {}", value_type(*returns))
            };
            let mut lines = vec![format!("{indent}fn {id}({params}){result} {{")];
            lines.extend(inner(body, indent));
            lines.push(format!("{indent}}}"));
            lines
        }
    }
}

pub fn render(program: &Program) -> String {
    let mut lines = program
        .body
        .iter()
        .filter(|stmt| matches!(stmt, Stmt::Function { .. }))
        .flat_map(|stmt| statement(stmt, ""))
        .collect::<Vec<_>>();
    lines.push("fn main() {".into());
    if program.body.is_empty() {
        lines.push(format!("  {PENDING};"));
    }
    lines.extend(
        program
            .body
            .iter()
            .filter(|stmt| !matches!(stmt, Stmt::Function { .. }))
            .flat_map(|stmt| statement(stmt, "  ")),
    );
    lines.push("}".into());
    format!("{}\n", lines.join("\n"))
}

fn validate<'a>(source: &'a str, signal: &'a Signal) -> BoxFuture<'a, jev_sdk::Result<()>> {
    Box::pin(async move {
        let dir = toolchain::temp_dir("jev-rust-")?;
        toolchain::write_file(dir.path().join("main.rs"), source).await?;
        toolchain::run_tool(
            "rustc",
            &[
                "--edition",
                "2021",
                "--crate-type",
                "bin",
                "--emit=metadata",
                "-o",
                "out",
                "main.rs",
            ],
            ToolRun {
                name: "Rust",
                signal,
                timeout: Duration::from_secs(30),
                cwd: Some(dir.path()),
                env: &[],
                missing: Some("Rust validation needs rustc on PATH."),
            },
        )
        .await
        .map_err(Into::into)
    })
}

pub fn dialect() -> Dialect {
    Dialect {
        id: "rust", name: "Rust", extensions: &[".rs"], languages: &["rust"],
        keywords: "as break const continue crate else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while async await dyn abstract become box do final macro override priv typeof unsized virtual yield try gen union macro_rules raw safe main println".split_whitespace().map(str::to_owned).collect::<HashSet<_>>(),
        builtins: IndexMap::new(),
        features: Features { functions: true, while_loop: true, range: true, foreach: false, list: false, index: false, compare_strings: false, concat: false },
        typed: true, render, validate,
    }
}
