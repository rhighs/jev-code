use std::time::Duration;

use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use jev_sdk::{Result, Signal};

use crate::decision_context::PENDING;

use super::core::{self, Dialect, Expr, ExprSyntax, Features, Program, Stmt, ValueType};
use super::toolchain::{self, ToolRun};

fn go_type(value_type: ValueType) -> &'static str {
    match value_type {
        ValueType::String => "string",
        ValueType::Bool => "bool",
        _ => "int",
    }
}

pub fn expr(value: &Expr) -> String {
    core::expr_renderer(
        value,
        &ExprSyntax::new(|items| format!("[]int{{{}}}", items.join(", "))),
    )
}

fn inner(body: &[Stmt], indent: &str) -> Vec<String> {
    let next = format!("{indent}\t");
    if body.is_empty() {
        vec![format!("{next}{PENDING}")]
    } else {
        body.iter()
            .filter(|stmt| !matches!(stmt, Stmt::Function { .. }))
            .flat_map(|stmt| statement(stmt, &next))
            .collect()
    }
}

fn statement(stmt: &Stmt, indent: &str) -> Vec<String> {
    match stmt {
        Stmt::Hole => vec![format!("{indent}{PENDING}")],
        Stmt::Print { value } => vec![format!("{indent}fmt.Println({})", expr(value))],
        Stmt::Expr { value } => vec![format!("{indent}{}", expr(value))],
        Stmt::Assign {
            id, value, declare, ..
        } => {
            let mut lines = vec![format!(
                "{indent}{id} {} {}",
                if *declare { ":=" } else { "=" },
                expr(value)
            )];
            if *declare {
                lines.push(format!("{indent}_ = {id}"));
            }
            lines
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
            let mut lines = vec![format!("{indent}for {} {{", expr(test))];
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
            let mut lines = vec![
                format!(
                    "{indent}for {id} := {}; {id} < {}; {id}++ {{",
                    expr(start),
                    expr(stop)
                ),
                format!("{indent}\t_ = {id}"),
            ];
            lines.extend(inner(body, indent));
            lines.push(format!("{indent}}}"));
            lines
        }
        Stmt::Foreach {
            id, iterable, body, ..
        } => {
            let mut lines = vec![format!(
                "{indent}for _, {id} := range {} {{",
                expr(iterable)
            )];
            lines.extend(inner(body, indent));
            lines.push(format!("{indent}}}"));
            lines
        }
        Stmt::Return { value } => vec![format!(
            "{indent}return{}",
            value
                .as_ref()
                .map_or_else(String::new, |value| format!(" {}", expr(value)))
        )],
        Stmt::Break => vec![format!("{indent}break")],
        Stmt::Continue => vec![format!("{indent}continue")],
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
                        "{param} {}",
                        go_type(param_types.get(i).copied().unwrap_or(ValueType::Number))
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let returns = if *returns == ValueType::Void {
                String::new()
            } else {
                format!(" {}", go_type(*returns))
            };
            let mut lines = vec![format!("func {id}({params}){returns} {{")];
            lines.extend(inner(body, ""));
            lines.push("}".into());
            lines
        }
    }
}

pub fn render(program: &Program) -> String {
    let mut lines = Vec::new();
    fn functions(body: &[Stmt], lines: &mut Vec<String>) {
        for stmt in body {
            if matches!(stmt, Stmt::Function { .. }) {
                lines.extend(statement(stmt, ""));
                lines.push(String::new());
            }
            match stmt {
                Stmt::If { body, orelse, .. } => {
                    functions(body, lines);
                    functions(orelse, lines);
                }
                Stmt::While { body, .. }
                | Stmt::Range { body, .. }
                | Stmt::Foreach { body, .. }
                | Stmt::Function { body, .. } => functions(body, lines),
                _ => {}
            }
        }
    }
    functions(&program.body, &mut lines);
    lines.push("func main() {".into());
    if program.body.is_empty() {
        lines.push(format!("\t{PENDING}"));
    } else {
        for stmt in &program.body {
            if !matches!(stmt, Stmt::Function { .. }) {
                lines.extend(statement(stmt, "\t"));
            }
        }
    }
    lines.push("}".into());
    let body = lines.join("\n");
    format!(
        "package main\n\n{}{body}\n",
        if body.contains("fmt.Println(") {
            "import \"fmt\"\n\n"
        } else {
            ""
        }
    )
}

fn validate<'a>(source: &'a str, signal: &'a Signal) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
        let dir = toolchain::temp_dir("jev-go-")?;
        let path = dir.path().join("main.go");
        toolchain::write_file(&path, source).await?;
        toolchain::write_file(dir.path().join("go.mod"), "module jev\n\ngo 1.21\n").await?;
        let cache = std::env::temp_dir().join("jev-gocache");
        let cache = cache.to_string_lossy();
        toolchain::run_tool(
            "go",
            &["vet", "./..."],
            ToolRun {
                name: "Go",
                signal,
                timeout: Duration::from_secs(60),
                cwd: Some(dir.path()),
                env: &[
                    ("GOFLAGS", "-mod=mod"),
                    ("GO111MODULE", "on"),
                    ("GOCACHE", cache.as_ref()),
                ],
                missing: Some("Go validation needs go on PATH."),
            },
        )
        .await
        .map_err(Into::into)
    })
}

pub fn dialect() -> Dialect {
    Dialect {
        id: "go", name: "Go", extensions: &[".go"], languages: &["go", "golang"],
        keywords: "break case chan const continue default defer else fallthrough for func go goto if import interface map package range return select struct switch type var main fmt len append make nil int string bool true false".split_whitespace().map(str::to_owned).collect(),
        builtins: IndexMap::new(), features: Features { functions: true, while_loop: true, range: true, ..Features::default() }, typed: true, render, validate,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn renders_unused_declarations_without_fmt_and_marks_pending_blocks() {
        let program = serde_json::from_value(json!({ "body": [{ "kind": "assign", "id": "x", "value": { "kind": "bool", "value": true }, "declare": true, "type": "bool" }] })).unwrap();
        assert_eq!(
            render(&program),
            "package main\n\nfunc main() {\n\tx := true\n\t_ = x\n}\n"
        );
        let program = serde_json::from_value(json!({ "body": [{ "kind": "range", "id": "i", "start": { "kind": "number", "value": 0 }, "stop": { "kind": "number", "value": 2 }, "body": [] }] })).unwrap();
        assert!(
            render(&program)
                .contains("\tfor i := 0; i < 2; i++ {\n\t\t_ = i\n\t\t__jev_pending__\n\t}")
        );
    }

    #[tokio::test]
    async fn vet_accepts_output_and_rejects_broken_or_unused_declarations() {
        let dialect = dialect();
        let accepted = (dialect.validate)("package main\nfunc main() {}\n", &Signal::never()).await;
        if accepted
            .as_ref()
            .is_err_and(|error| error.message().contains("needs go on PATH"))
        {
            return;
        }
        accepted.unwrap();
        assert!(
            (dialect.validate)("package main\nfunc main() { x := }", &Signal::never())
                .await
                .unwrap_err()
                .message()
                .contains("Go validation failed")
        );
        assert!(
            (dialect.validate)("package main\nfunc main() { x := 1 }", &Signal::never())
                .await
                .unwrap_err()
                .message()
                .contains("declared and not used")
        );
    }
}
