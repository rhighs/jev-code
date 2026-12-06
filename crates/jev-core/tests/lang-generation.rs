#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use jev_core::decisions::Decisions;
    use jev_core::generation::GenerateOptions;
    use jev_core::lang::{c, core, go, javascript};
    use jev_core::run_context::RunContext;
    use jev_sdk::Signal;
    use jev_sdk::testing::{self, ScriptedProvider};
    use serde_json::json;

    type Script = fn(&str, &[String], usize) -> String;

    fn full_script(slot: &str, criteria: &[String], n: usize) -> String {
        match slot {
            "module_body" => ["assign", "function", "range", "while", "print", "finish"]
                .get(n)
                .unwrap_or(&"finish")
                .to_string(),
            "assignment_target" => if criteria.iter().any(|c| c == "name_0") {
                "name_0"
            } else {
                "new"
            }
            .into(),
            "assignment_name" => "total".into(),
            "value" | "right" | "start" | "stop" | "argument_1" => "number".into(),
            "number" => "0".into(),
            "function_name" | "operator" => if slot == "function_name" {
                "add"
            } else if criteria.iter().any(|c| c == "gt") {
                "gt"
            } else {
                "add"
            }
            .into(),
            "parameter_count" => "2".into(),
            "parameter_0" => "a".into(),
            "parameter_1" => "b".into(),
            "function_body" => if n == 0 { "if" } else { "return" }.into(),
            "condition" => "compare".into(),
            "left" | "argument_0" => "name".into(),
            "reference" | "callee" => criteria.last().unwrap().clone(),
            "if_body" => if n == 0 { "return" } else { "finish" }.into(),
            "returned" => if n == 0 { "name" } else { "binary" }.into(),
            "else_branch" => "no".into(),
            "loop_variable" => "i".into(),
            "loop_body" => ["assign", "finish", "break", "finish"]
                .get(n)
                .unwrap_or(&"finish")
                .to_string(),
            "printed" => if n == 0 { "call" } else { "string" }.into(),
            "string" => "custom".into(),
            "singleton" => "true".into(),
            _ => criteria[0].clone(),
        }
    }

    async fn run(
        dialect: &core::Dialect,
        prompt: &str,
        script: Script,
        max_steps: usize,
    ) -> jev_sdk::Result<(String, Vec<String>)> {
        let seen = Mutex::new(HashMap::<String, usize>::new());
        let previews = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&previews);
        let provider = ScriptedProvider::responder(Box::new(move |state, questions| {
            let slot = state["generation"]["slot"].as_str().unwrap();
            captured.lock().unwrap().push(
                state["generation"]["partialSource"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
            let criteria = questions["selection"]["criteria"].as_object().unwrap();
            let keys = criteria.keys().cloned().collect::<Vec<_>>();
            let mut seen = seen.lock().unwrap();
            let n = seen.entry(slot.into()).or_default();
            let answer = script(slot, &keys, *n);
            *n += 1;
            let quoted = json!(answer).to_string();
            let choice = keys
                .iter()
                .find(|key| **key == answer)
                .or_else(|| {
                    criteria
                        .iter()
                        .find(|(_, v)| {
                            **v == answer
                                || **v == quoted
                                || (slot == "number"
                                    && v.as_str().and_then(|v| v.parse::<f64>().ok())
                                        == answer.parse::<f64>().ok())
                        })
                        .map(|(key, _)| key)
                })
                .unwrap_or_else(|| panic!("No {answer} for {slot}: {criteria:?}"));
            let probabilities = keys
                .iter()
                .map(|key| (key.as_str(), f64::from(key == choice)))
                .collect::<Vec<_>>();
            Ok(testing::response(
                json!({"selection": testing::choice_answer(choice, &probabilities)}),
            ))
        }));
        let decisions = Decisions::new(
            provider,
            400,
            &Signal::never(),
            4,
            RunContext::default(),
            None,
        );
        let source = core::generate_program(
            dialect,
            &decisions,
            json!({"task": {"prompt": prompt}}).as_object().unwrap(),
            "content",
            &GenerateOptions {
                max_steps,
                max_bytes: 20_000,
                ..GenerateOptions::default()
            },
        )
        .await?;
        let previews = previews.lock().unwrap().clone();
        Ok((source, previews))
    }

    #[tokio::test]
    async fn javascript_and_typescript_render_all_productions_and_previews() {
        let (source, previews) = run(
            &javascript::javascript_dialect(),
            "add numbers and print the total.",
            full_script,
            200,
        )
        .await
        .unwrap();
        assert_eq!(
            source,
            "let total = 0;\nfunction add(a, b) {\n  if (b > 0) {\n    return b;\n  }\n  return b + 0;\n}\nfor (let i = 0; i < 0; i++) {\n  total = 0;\n}\nwhile (total > 0) {\n  break;\n}\nconsole.log(add(total, 0));\n"
        );
        assert!(previews.iter().any(|p| p.contains("__jev_pending__")));
        (javascript::javascript_dialect().validate)(&source, &Signal::never())
            .await
            .unwrap();
        let (source, _) = run(
            &javascript::typescript_dialect(),
            "add numbers and print the total.",
            full_script,
            200,
        )
        .await
        .unwrap();
        assert!(source.starts_with("let total: number = 0;"));
        assert!(source.contains("function add(a, b) {"));
        (javascript::typescript_dialect().validate)(&source, &Signal::never())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn go_renders_all_productions_and_pending_main() {
        let (source, previews) = run(
            &go::dialect(),
            "add numbers and print the total.",
            full_script,
            200,
        )
        .await
        .unwrap();
        assert_eq!(
            source,
            "package main\n\nimport \"fmt\"\n\nfunc add(a int, b int) int {\n\tif b > 0 {\n\t\treturn b\n\t}\n\treturn b + 0\n}\n\nfunc main() {\n\ttotal := 0\n\t_ = total\n\tfor i := 0; i < 0; i++ {\n\t\t_ = i\n\t\ttotal = 0\n\t}\n\tfor total > 0 {\n\t\tbreak\n\t}\n\tfmt.Println(add(total, 0))\n}\n"
        );
        assert!(
            previews
                .iter()
                .any(|p| p.contains("func main() {\n\t__jev_pending__\n}"))
        );
        if std::process::Command::new("go")
            .arg("version")
            .output()
            .is_ok()
        {
            (go::dialect().validate)(&source, &Signal::never())
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn c_renders_functions_first_and_typed_prints() {
        fn script(slot: &str, criteria: &[String], n: usize) -> String {
            match slot {
                "module_body" => [
                    "assign", "assign", "assign", "function", "range", "while", "print", "print",
                    "print", "finish",
                ]
                .get(n)
                .unwrap_or(&"finish")
                .to_string(),
                "assignment_target" => if n < 2 { "new" } else { "name_0" }.into(),
                "assignment_name" => ["total", "message", "result"][n].into(),
                "value" => ["number", "string", "boolean", "binary"][n].into(),
                "number" => ["0", "0", "0", "10", "0", "1"][n].into(),
                "string" => "hello".into(),
                "function_body" => if n == 0 { "if" } else { "finish" }.into(),
                "right" => if n == 1 || n == 2 { "name" } else { "number" }.into(),
                "reference" => ["b", "b", "a", "b", "total", "i", "message", "result"][n].into(),
                "if_body" | "else_body" => "return".into(),
                "else_branch" => "yes".into(),
                "printed" => if n == 0 { "call" } else { "name" }.into(),
                _ => full_script(slot, criteria, n),
            }
        }
        let (source, previews) = run(
            &c::dialect(),
            "add numbers, print hello, the total and the result.",
            script,
            200,
        )
        .await
        .unwrap();
        assert_eq!(
            source,
            "#include <stdio.h>\n#include <stdbool.h>\n\nlong add(long a, long b) {\n  if (b > 0L) {\n    return b;\n  } else {\n    return a + b;\n  }\n}\n\nint main(void) {\n  long total = 0L;\n  const char *message = \"hello\";\n  bool result = true;\n  for (long i = 0L; i < 10L; i++) {\n    total = total + i;\n  }\n  while (total > 0L) {\n    break;\n  }\n  printf(\"%ld\\n\", add(total, 1L));\n  printf(\"%s\\n\", message);\n  printf(\"%s\\n\", (result) ? \"true\" : \"false\");\n  return 0;\n}\n"
        );
        assert!(
            previews
                .iter()
                .any(|p| p.contains("  long total = __jev_pending__;"))
        );
        assert!(
            previews
                .iter()
                .any(|p| p.contains("printf(\"%s\\n\", __jev_pending__);"))
        );
        assert_eq!(c::dialect().id, "c");
        assert_eq!(c::dialect().extensions, &[".c"]);
        assert_eq!(c::dialect().languages, &["c"]);
        if std::process::Command::new("gcc")
            .arg("--version")
            .output()
            .is_ok()
        {
            (c::dialect().validate)(&source, &Signal::never())
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn repeated_statements_stop_and_step_budget_is_enforced() {
        let (source, _) = run(
            &javascript::typescript_dialect(),
            "write a program",
            |slot, criteria, _| match slot {
                "module_body" => "assign".into(),
                "assignment_target" => if criteria.iter().any(|c| c == "name_0") {
                    "name_0"
                } else {
                    "new"
                }
                .into(),
                "assignment_name" => "i".into(),
                "value" => "number".into(),
                "number" => "0".into(),
                _ => criteria[0].clone(),
            },
            200,
        )
        .await
        .unwrap();
        assert_eq!(source.lines().count(), 2);
        let error = run(&javascript::javascript_dialect(), "Loop.", full_script, 3)
            .await
            .unwrap_err();
        assert!(error.message().contains("budget"));
    }

    #[tokio::test]
    async fn javascript_composes_custom_strings_and_indexes_lists() {
        fn script(slot: &str, criteria: &[String], n: usize) -> String {
            match slot {
                "module_body" => ["assign", "print", "print", "finish"]
                    .get(n)
                    .unwrap_or(&"finish")
                    .to_string(),
                "assignment_name" => "items".into(),
                "value" => "list".into(),
                "element_count" => "2".into(),
                "number" => if n == 1 { "2" } else { "1" }.into(),
                "printed" => if n == 0 { "index" } else { "string" }.into(),
                "object" => "name".into(),
                "index" => "number".into(),
                "string" => "custom".into(),
                slot if slot.starts_with("element_") => "number".into(),
                slot if slot.starts_with("string_token:") => {
                    match serde_json::from_str::<String>(&slot[13..])
                        .unwrap()
                        .as_str()
                    {
                        "" => "Print",
                        "Print" => " ",
                        "Print " => "hello",
                        _ => "end",
                    }
                    .into()
                }
                _ => criteria[0].clone(),
            }
        }
        let (source, _) = run(
            &javascript::javascript_dialect(),
            "Print hello.",
            script,
            200,
        )
        .await
        .unwrap();
        assert_eq!(
            source,
            "let items = [1, 2];\nconsole.log(items[1]);\nconsole.log(\"Print hello\");\n"
        );
    }

    #[tokio::test]
    async fn javascript_prefers_known_literals_and_longest_continuations() {
        fn script(slot: &str, criteria: &[String], _: usize) -> String {
            match slot {
                "module_body" => if criteria.iter().any(|c| c == "finish") {
                    "finish"
                } else {
                    "print"
                }
                .into(),
                "printed" => "string".into(),
                "string" => "custom".into(),
                slot if slot.starts_with("string_token:") => {
                    match serde_json::from_str::<String>(&slot[13..])
                        .unwrap()
                        .as_str()
                    {
                        "" => "Hello".into(),
                        "Hello" => criteria[0].clone(),
                        _ => "end".into(),
                    }
                }
                _ => "finish".into(),
            }
        }
        let (source, _) = run(
            &javascript::javascript_dialect(),
            "Print \"Hello, world!\".",
            script,
            200,
        )
        .await
        .unwrap();
        assert_eq!(source, "console.log(\"Hello, world!\");\n");
    }

    #[tokio::test]
    async fn custom_string_obeys_its_byte_budget() {
        fn script(slot: &str, criteria: &[String], _: usize) -> String {
            match slot {
                "module_body" => if criteria.iter().any(|c| c == "finish") {
                    "finish"
                } else {
                    "print"
                }
                .into(),
                "printed" => "string".into(),
                "string" => "custom".into(),
                "string_token:\"\"" => "x".repeat(2400),
                _ => "end".into(),
            }
        }
        let error = run(
            &javascript::javascript_dialect(),
            &format!("Print {}.", "x".repeat(2400)),
            script,
            200,
        )
        .await
        .unwrap_err();
        assert!(
            error
                .message()
                .contains("AST string exceeds its byte budget")
        );
    }
}
