use std::collections::HashSet;
use std::time::Duration;

use indexmap::IndexMap;

use futures_util::future::BoxFuture;

use crate::decision_context::PENDING;
use crate::error::Result;
use crate::signal::Signal;

use super::core::{self, Builtin, Dialect, Expr, ExprSyntax, Features, Program, Stmt, ValueType};
use super::toolchain::{self, ToolRun};

fn expr(value: &Expr) -> String {
    let mut syntax = ExprSyntax::new(|items| format!("[{}]", items.join(", ")));
    syntax.string = |value| core::escape_double_quoted(value).replace('#', "\\#");
    core::expr_renderer(value, &syntax)
}

fn inner(body: &[Stmt], indent: &str) -> Vec<String> {
    let indent = format!("{indent}  ");
    if body.is_empty() {
        vec![format!("{indent}{PENDING}")]
    } else {
        body.iter()
            .flat_map(|stmt| statement(stmt, &indent))
            .collect()
    }
}

fn statement(stmt: &Stmt, indent: &str) -> Vec<String> {
    match stmt {
        Stmt::Hole => vec![format!("{indent}{PENDING}")],
        Stmt::Print { value } => vec![format!("{indent}puts {}", expr(value))],
        Stmt::Expr { value } => vec![format!("{indent}{}", expr(value))],
        Stmt::Assign { id, value, .. } => vec![format!("{indent}{id} = {}", expr(value))],
        Stmt::If { test, body, orelse } => {
            let mut lines = vec![format!("{indent}if {}", expr(test))];
            lines.extend(inner(body, indent));
            if !orelse.is_empty() {
                lines.push(format!("{indent}else"));
                lines.extend(inner(orelse, indent));
            }
            lines.push(format!("{indent}end"));
            lines
        }
        Stmt::While { test, body } => {
            let mut lines = vec![format!("{indent}while {}", expr(test))];
            lines.extend(inner(body, indent));
            lines.push(format!("{indent}end"));
            lines
        }
        Stmt::Range {
            id,
            start,
            stop,
            body,
        } => {
            let mut lines = vec![format!(
                "{indent}({}...{}).each do |{id}|",
                expr(start),
                expr(stop)
            )];
            lines.extend(inner(body, indent));
            lines.push(format!("{indent}end"));
            lines
        }
        Stmt::Foreach {
            id, iterable, body, ..
        } => {
            let mut lines = vec![format!("{indent}{}.each do |{id}|", expr(iterable))];
            lines.extend(inner(body, indent));
            lines.push(format!("{indent}end"));
            lines
        }
        Stmt::Return { value } => vec![format!(
            "{indent}return{}",
            value
                .as_ref()
                .map_or_else(String::new, |value| format!(" {}", expr(value)))
        )],
        Stmt::Break => vec![format!("{indent}break")],
        Stmt::Continue => vec![format!("{indent}next")],
        Stmt::Function {
            id, params, body, ..
        } => {
            let mut lines = vec![format!("{indent}def {id}({})", params.join(", "))];
            lines.extend(inner(body, indent));
            lines.push(format!("{indent}end"));
            lines
        }
    }
}

pub fn render(program: &Program) -> String {
    let lines = program
        .body
        .iter()
        .flat_map(|stmt| statement(stmt, ""))
        .collect::<Vec<_>>();
    if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    }
}

fn validate<'a>(source: &'a str, signal: &'a Signal) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
        let dir = toolchain::temp_dir("jev-ruby-")?;
        let path = dir.path().join("main.rb");
        toolchain::write_file(&path, source).await?;
        let path = path.to_string_lossy();
        toolchain::run_tool(
            "ruby",
            &["-c", path.as_ref()],
            ToolRun {
                name: "Ruby",
                signal,
                timeout: Duration::from_secs(10),
                cwd: None,
                env: &[],
                missing: Some("Ruby validation needs ruby on PATH."),
            },
        )
        .await
        .map_err(Into::into)
    })
}

pub fn dialect() -> Dialect {
    Dialect {
        id: "ruby", name: "Ruby", extensions: &[".rb"], languages: &["ruby"],
        keywords: "__ENCODING__ __LINE__ __FILE__ BEGIN END alias and begin break case class def defined? do else elsif end ensure false for if in module next nil not or redo rescue retry return self super then true undef unless until when while yield puts print p require gets".split_whitespace().map(str::to_owned).collect::<HashSet<_>>(),
        builtins: IndexMap::from([
            ("Integer".into(), Builtin { arity: vec![1], params: vec![], returns: ValueType::Number }),
            ("String".into(), Builtin { arity: vec![1], params: vec![], returns: ValueType::String }),
        ]),
        features: Features { functions: true, while_loop: true, range: true, foreach: true, list: true, index: true, compare_strings: true, concat: true }, typed: false, render, validate,
    }
}
