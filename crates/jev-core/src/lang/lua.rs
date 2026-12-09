use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;

use indexmap::IndexMap;

use futures_util::future::BoxFuture;
use regex::Regex;

use crate::decision_context::PENDING;
use crate::error::{Error, Result};
use crate::signal::Signal;

use super::core::{
    self, BinOp, Builtin, CmpOp, Dialect, Expr, ExprSyntax, Features, Program, Stmt, ValueType,
};
use super::toolchain::{self, ToolRun};

static UNICODE_ESCAPE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\\u([0-9a-fA-F]{4})").ok());

fn string(value: &str) -> String {
    let quoted = core::escape_double_quoted(value);
    match UNICODE_ESCAPE.as_ref() {
        Some(pattern) => pattern.replace_all(&quoted, "\\u{$1}").into_owned(),
        None => quoted,
    }
}

pub fn expr(value: &Expr) -> String {
    let mut syntax = ExprSyntax::new(|items| format!("{{{}}}", items.join(", ")));
    syntax.string = string;
    syntax.bin = |op| {
        if op == BinOp::Concat {
            ".."
        } else {
            op.token()
        }
    };
    syntax.cmp = |op| if op == CmpOp::Ne { "~=" } else { op.token() };
    syntax.index = Some(|target, index, syntax| {
        let value = core::expr_renderer(target, syntax);
        let prefix = if matches!(
            target,
            Expr::Name { .. } | Expr::Call { .. } | Expr::Index { .. } | Expr::Hole
        ) {
            value
        } else {
            format!("({value})")
        };
        format!("{prefix}[({}) + 1]", core::expr_renderer(index, syntax))
    });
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

fn loop_body(body: &[Stmt], indent: &str) -> Vec<String> {
    let mut lines = if let Some((last @ Stmt::Return { .. }, head)) = body.split_last() {
        let mut lines = head
            .iter()
            .flat_map(|stmt| statement(stmt, &format!("{indent}  ")))
            .collect::<Vec<_>>();
        lines.push(format!("{indent}  do {} end", statement(last, "").join("")));
        lines
    } else {
        inner(body, indent)
    };
    lines.push(format!("{indent}  ::continue_label::"));
    lines.push(format!("{indent}end"));
    lines
}

fn statement(stmt: &Stmt, indent: &str) -> Vec<String> {
    match stmt {
        Stmt::Hole => vec![format!("{indent}{PENDING}")],
        Stmt::Print { value } => vec![format!("{indent}print({})", expr(value))],
        Stmt::Expr { value } => vec![format!("{indent}{}", expr(value))],
        Stmt::Assign {
            id, value, declare, ..
        } => vec![format!(
            "{indent}{}{id} = {}",
            if *declare { "local " } else { "" },
            expr(value)
        )],
        Stmt::If { test, body, orelse } => {
            let mut lines = vec![format!("{indent}if {} then", expr(test))];
            lines.extend(inner(body, indent));
            if !orelse.is_empty() {
                lines.push(format!("{indent}else"));
                lines.extend(inner(orelse, indent));
            }
            lines.push(format!("{indent}end"));
            lines
        }
        Stmt::While { test, body } => {
            let mut lines = vec![format!("{indent}while {} do", expr(test))];
            lines.extend(loop_body(body, indent));
            lines
        }
        Stmt::Range {
            id,
            start,
            stop,
            body,
        } => {
            let mut lines = vec![format!(
                "{indent}for {id} = {}, ({}) - 1 do",
                expr(start),
                expr(stop)
            )];
            lines.extend(loop_body(body, indent));
            lines
        }
        Stmt::Foreach {
            id, iterable, body, ..
        } => {
            let mut lines = vec![format!(
                "{indent}for _, {id} in ipairs({}) do",
                expr(iterable)
            )];
            lines.extend(loop_body(body, indent));
            lines
        }
        Stmt::Return { value } => vec![format!(
            "{indent}return{}",
            value
                .as_ref()
                .map_or_else(String::new, |value| format!(" {}", expr(value)))
        )],
        Stmt::Break => vec![format!("{indent}break")],
        Stmt::Continue => vec![format!("{indent}goto continue_label")],
        Stmt::Function {
            id, params, body, ..
        } => {
            let mut lines = vec![format!(
                "{indent}local function {id}({})",
                params.join(", ")
            )];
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
        let dir = toolchain::temp_dir("jev-lua-")?;
        let file = dir.path().join("main.lua");
        toolchain::write_file(&file, source).await?;
        let path = file.to_string_lossy();
        let options = || ToolRun {
            name: "Lua",
            signal,
            timeout: Duration::from_secs(10),
            cwd: Some(dir.path()),
            env: &[],
            missing: None,
        };
        match toolchain::run_tool("luac", &["-p", path.as_ref()], options()).await {
            Ok(()) => Ok(()),
            Err(error) if error.is_missing() => {
                let script = format!("assert(loadfile({}))", string(&path));
                toolchain::run_tool("lua", &["-e", &script], options())
                    .await
                    .map_err(|error| {
                        if error.is_missing() {
                            Error::failed("Lua validation needs luac or lua on PATH.")
                        } else {
                            error.into()
                        }
                    })
            }
            Err(error) => Err(error.into()),
        }
    })
}

pub fn dialect() -> Dialect {
    Dialect {
        id: "lua", name: "Lua", extensions: &[".lua"], languages: &["lua"],
        keywords: "and break do else elseif end false for function goto if in local nil not or repeat return then true until while print ipairs pairs tostring tonumber string table math".split_whitespace().map(str::to_owned).collect::<HashSet<_>>(),
        builtins: IndexMap::from([
            ("tostring".into(), Builtin { arity: vec![1], params: vec![], returns: ValueType::String }),
            ("tonumber".into(), Builtin { arity: vec![1], params: vec![], returns: ValueType::Number }),
        ]),
        features: Features { functions: true, while_loop: true, range: true, foreach: true, list: true, index: true, compare_strings: true, concat: true }, typed: false, render, validate,
    }
}
