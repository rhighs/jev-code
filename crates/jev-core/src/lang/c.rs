use std::collections::BTreeSet;
use std::time::Duration;

use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use jev_sdk::{Error, Result, Signal};

use crate::decision_context::PENDING;

use super::core::{self, Dialect, Expr, Features, Program, Stmt, Symbol, SymbolKind, ValueType};
use super::toolchain::{self, ToolRun};

fn c_type(value_type: ValueType) -> &'static str {
    match value_type {
        ValueType::String => "const char *",
        ValueType::Bool => "bool ",
        ValueType::Void => "void ",
        _ => "long ",
    }
}

fn numeric(value: f64) -> String {
    if !value.is_finite() {
        return "0L".into();
    }
    let value = value.trunc();
    let text = if value.abs() >= 1e21 {
        format!("((long){value:e})")
    } else {
        format!("{value:.0}L")
    };
    if value < 0.0 {
        format!("({text})")
    } else {
        text
    }
}

fn string(value: &str) -> String {
    let mut result = String::from("\"");
    for ch in value.chars() {
        match ch {
            '\\' => result.push_str("\\\\"),
            '"' => result.push_str("\\\""),
            '?' => result.push_str("\\?"),
            '\0' => result.push_str("\\000"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            '\u{8}' => result.push_str("\\b"),
            '\u{c}' => result.push_str("\\f"),
            ch if ch < ' ' || ch == '\u{7f}' => {
                result.push_str(&format!("\\{:03o}", u32::from(ch)))
            }
            ch => result.push(ch),
        }
    }
    result.push('"');
    result
}

pub fn expr(expr: &Expr) -> String {
    match expr {
        Expr::Hole => PENDING.into(),
        Expr::String { value } => string(value),
        Expr::Number { value } => numeric(*value),
        Expr::Bool { value } => value.to_string(),
        Expr::Name { id } => id.clone(),
        Expr::Binary { op, left, right } => format!(
            "{} {} {}",
            core::group(left, self::expr(left)),
            op.token(),
            core::group(right, self::expr(right))
        ),
        Expr::Compare { op, left, right } => format!(
            "{} {} {}",
            core::group(left, self::expr(left)),
            op.token(),
            core::group(right, self::expr(right))
        ),
        Expr::Call { callee, args } => format!(
            "{callee}({})",
            args.iter().map(self::expr).collect::<Vec<_>>().join(", ")
        ),
        Expr::List { items } => format!(
            "{{{}}}",
            items.iter().map(self::expr).collect::<Vec<_>>().join(", ")
        ),
        Expr::Index { target, index } => format!("{}[{}]", self::expr(target), self::expr(index)),
    }
}

struct Renderer {
    includes: BTreeSet<&'static str>,
}

impl Renderer {
    fn register_type(&mut self, value_type: ValueType) -> &'static str {
        if value_type == ValueType::Bool {
            self.includes.insert("stdbool.h");
        }
        c_type(value_type)
    }

    fn expression(&mut self, expr: &Expr) -> String {
        match expr {
            Expr::Bool { .. } => {
                self.includes.insert("stdbool.h");
            }
            Expr::Binary { left, right, .. } | Expr::Compare { left, right, .. } => {
                self.expression(left);
                self.expression(right);
            }
            Expr::Index { target, index } => {
                self.expression(target);
                self.expression(index);
            }
            Expr::List { items: args } | Expr::Call { args, .. } => {
                for arg in args {
                    self.expression(arg);
                }
            }
            _ => {}
        }
        self::expr(expr)
    }

    fn statements(
        &mut self,
        body: &[Stmt],
        indent: &str,
        symbols: &mut IndexMap<String, Symbol>,
    ) -> Vec<String> {
        body.iter()
            .flat_map(|stmt| self.statement(stmt, indent, symbols))
            .collect()
    }

    fn inner(
        &mut self,
        body: &[Stmt],
        indent: &str,
        symbols: &IndexMap<String, Symbol>,
    ) -> Vec<String> {
        let indent = format!("{indent}  ");
        if body.is_empty() {
            vec![format!("{indent}{PENDING};")]
        } else {
            self.statements(body, &indent, &mut symbols.clone())
        }
    }

    fn statement(
        &mut self,
        stmt: &Stmt,
        indent: &str,
        symbols: &mut IndexMap<String, Symbol>,
    ) -> Vec<String> {
        match stmt {
            Stmt::Hole => vec![format!("{indent}{PENDING};")],
            Stmt::Print { value } => {
                self.includes.insert("stdio.h");
                let rendered = self.expression(value);
                let value_type = core::type_of(value, symbols);
                let (format, value) = match value_type {
                    ValueType::String => ("%s", rendered),
                    ValueType::Bool => (
                        "%s",
                        if core::has_hole(value) {
                            rendered
                        } else {
                            format!("({rendered}) ? \"true\" : \"false\"")
                        },
                    ),
                    ValueType::Unknown => ("%s", rendered),
                    _ => ("%ld", rendered),
                };
                vec![format!("{indent}printf(\"{format}\\n\", {value});")]
            }
            Stmt::Expr { value } => vec![format!("{indent}{};", self.expression(value))],
            Stmt::Assign {
                id,
                value,
                declare,
                value_type,
            } => {
                let inferred = *value_type;
                let declaration = if inferred == ValueType::Unknown {
                    "long "
                } else {
                    self.register_type(inferred)
                };
                if *declare {
                    symbols.insert(id.clone(), Symbol::variable(inferred));
                }
                vec![format!(
                    "{indent}{}{id} = {};",
                    if *declare { declaration } else { "" },
                    self.expression(value)
                )]
            }
            Stmt::If { test, body, orelse } => {
                let mut lines = vec![format!("{indent}if ({}) {{", self.expression(test))];
                lines.extend(self.inner(body, indent, symbols));
                if !orelse.is_empty() {
                    lines.push(format!("{indent}}} else {{"));
                    lines.extend(self.inner(orelse, indent, symbols));
                }
                lines.push(format!("{indent}}}"));
                lines
            }
            Stmt::While { test, body } => {
                let mut lines = vec![format!("{indent}while ({}) {{", self.expression(test))];
                lines.extend(self.inner(body, indent, symbols));
                lines.push(format!("{indent}}}"));
                lines
            }
            Stmt::Range {
                id,
                start,
                stop,
                body,
            } => {
                let mut local = symbols.clone();
                local.insert(id.clone(), Symbol::variable(ValueType::Number));
                let mut lines = vec![format!(
                    "{indent}for (long {id} = {}; {id} < {}; {id}++) {{",
                    self.expression(start),
                    self.expression(stop)
                )];
                lines.extend(self.inner(body, indent, &local));
                lines.push(format!("{indent}}}"));
                lines
            }
            Stmt::Foreach { .. } => unreachable!("C has no foreach."),
            Stmt::Return { value } => vec![format!(
                "{indent}return{};",
                value
                    .as_ref()
                    .map_or_else(String::new, |value| format!(" {}", self.expression(value)))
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
                let mut local: IndexMap<_, _> = symbols
                    .iter()
                    .filter(|(_, s)| s.kind == SymbolKind::Function)
                    .map(|(id, symbol)| (id.clone(), symbol.clone()))
                    .collect();
                for (i, param) in params.iter().enumerate() {
                    local.insert(
                        param.clone(),
                        Symbol::variable(param_types.get(i).copied().unwrap_or(ValueType::Number)),
                    );
                }
                let params = if params.is_empty() {
                    "void".into()
                } else {
                    params
                        .iter()
                        .enumerate()
                        .map(|(i, param)| {
                            format!(
                                "{}{param}",
                                self.register_type(
                                    param_types.get(i).copied().unwrap_or(ValueType::Number)
                                )
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let mut lines = vec![format!("{}{id}({params}) {{", self.register_type(*returns))];
                lines.extend(self.inner(body, "", &local));
                lines.push("}".into());
                lines
            }
        }
    }
}

pub fn render(program: &Program) -> String {
    let mut renderer = Renderer {
        includes: BTreeSet::new(),
    };
    let mut symbols = IndexMap::new();
    for stmt in &program.body {
        if let Stmt::Function {
            id,
            params,
            returns,
            ..
        } = stmt
        {
            symbols.insert(
                id.clone(),
                Symbol {
                    kind: SymbolKind::Function,
                    arity: Some(params.len()),
                    returns: Some(*returns),
                    ..Symbol::variable(ValueType::Unknown)
                },
            );
        }
    }
    let mut lines = Vec::new();
    for stmt in &program.body {
        if matches!(stmt, Stmt::Function { .. }) {
            lines.extend(renderer.statement(stmt, "", &mut symbols));
            lines.push(String::new());
        }
    }
    let main = program
        .body
        .iter()
        .filter(|stmt| !matches!(stmt, Stmt::Function { .. }))
        .cloned()
        .collect::<Vec<_>>();
    lines.push("int main(void) {".into());
    lines.extend(renderer.statements(&main, "  ", &mut symbols));
    lines.push("  return 0;".into());
    lines.push("}".into());
    let mut headers = Vec::new();
    for header in ["stdio.h", "stdbool.h"] {
        if renderer.includes.contains(header) {
            headers.push(format!("#include <{header}>"));
        }
    }
    if !headers.is_empty() {
        headers.push(String::new());
    }
    headers.extend(lines);
    format!("{}\n", headers.join("\n"))
}

fn validate<'a>(source: &'a str, signal: &'a Signal) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
        let dir = toolchain::temp_dir("jev-c-")?;
        let path = dir.path().join("main.c");
        toolchain::write_file(&path, source).await?;
        let path = path.to_string_lossy();
        let args = [
            "-Wall",
            "-fsyntax-only",
            "-Werror=implicit-function-declaration",
            "-x",
            "c",
            path.as_ref(),
        ];
        let options = || ToolRun {
            name: "C",
            signal,
            timeout: Duration::from_secs(20),
            cwd: None,
            env: &[],
            missing: None,
        };
        match toolchain::run_tool("gcc", &args, options()).await {
            Ok(()) => Ok(()),
            Err(error) if error.is_missing() => toolchain::run_tool("clang", &args, options())
                .await
                .map_err(|error| {
                    if error.is_missing() {
                        Error::failed("C validation needs gcc or clang on PATH.")
                    } else {
                        error.into()
                    }
                }),
            Err(error) => Err(error.into()),
        }
    })
}

pub fn dialect() -> Dialect {
    Dialect {
        id: "c", name: "C", extensions: &[".c"], languages: &["c"],
        keywords: "auto break case char const continue default do double else enum extern float for goto if inline int long register restrict return short signed sizeof static struct switch typedef union unsigned void volatile while _Alignas _Alignof _Atomic _Bool _Complex _Generic _Imaginary _Noreturn _Static_assert _Thread_local bool true false NULL main printf".split_whitespace().map(str::to_owned).collect(),
        builtins: IndexMap::new(),
        features: Features { functions: true, while_loop: true, range: true, ..Features::default() },
        typed: true, render, validate,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn renders_typed_prints_and_pending_slots() {
        let program = serde_json::from_value(
            json!({ "body": [{ "kind": "print", "value": { "kind": "number", "value": -1 } }] }),
        )
        .unwrap();
        assert_eq!(
            render(&program),
            "#include <stdio.h>\n\nint main(void) {\n  printf(\"%ld\\n\", (-1L));\n  return 0;\n}\n"
        );
        let program = serde_json::from_value(json!({ "body": [{ "kind": "while", "test": { "kind": "bool", "value": true }, "body": [] }, { "kind": "hole" }] })).unwrap();
        assert_eq!(
            render(&program),
            "#include <stdbool.h>\n\nint main(void) {\n  while (true) {\n    __jev_pending__;\n  }\n  __jev_pending__;\n  return 0;\n}\n"
        );
        assert_eq!(
            render(&Program::default()),
            "int main(void) {\n  return 0;\n}\n"
        );
        assert_eq!(string("\0\u{1}7?\"\\\n"), "\"\\000\\0017\\?\\\"\\\\\\n\"");
        assert_eq!(core::CmpOp::Eq.token(), "==");
    }

    #[tokio::test]
    async fn compiler_accepts_output_and_rejects_broken_source() {
        let dialect = dialect();
        let accepted = (dialect.validate)(&render(&Program::default()), &Signal::never()).await;
        if accepted
            .as_ref()
            .is_err_and(|error| error.message().contains("needs gcc or clang"))
        {
            return;
        }
        accepted.unwrap();
        assert!(
            (dialect.validate)("int main(void) { long = ; return 0; }", &Signal::never())
                .await
                .unwrap_err()
                .message()
                .contains("C validation failed")
        );
        assert!(
            (dialect.validate)(
                "int main(void) { undeclared(1); return 0; }",
                &Signal::never()
            )
            .await
            .unwrap_err()
            .message()
            .contains("implicit")
        );
    }
}
