#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use jev_core::decisions::Decisions;
    use jev_core::generation::GenerateOptions;
    use jev_core::lang::{c, core, go, index, javascript, lua, ruby, rust};
    use jev_core::run_context::RunContext;
    use jev_sdk::Signal;
    use jev_sdk::testing::{self, ScriptedProvider};
    use serde_json::json;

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
        script: impl Fn(&str, &[String], usize) -> String + Send + Sync + 'static,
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

    fn list_script(slot: &str, criteria: &[String], n: usize) -> String {
        match slot {
            "module_body" => ["assign", "print", "foreach", "print", "finish"]
                .get(n)
                .unwrap_or(&"finish")
                .to_string(),
            "assignment_name" => "items".into(),
            "value" => "list".into(),
            "element_count" => "2".into(),
            "element_0" | "element_1" | "index" => "number".into(),
            "number" => if n == 1 { "2" } else { "1" }.into(),
            "printed" => ["index", "name", "concat"]
                .get(n)
                .unwrap_or(&"concat")
                .to_string(),
            "object" | "iterable" => "name".into(),
            "loop_variable" => "x".into(),
            "loop_body" => if n == 0 { "print" } else { "finish" }.into(),
            "reference" => criteria.last().unwrap().clone(),
            "left" | "right" => "string".into(),
            "string" => if n == 0 { "Print" } else { "hello" }.into(),
            _ => criteria[0].clone(),
        }
    }

    fn lua_script(slot: &str, criteria: &[String], n: usize) -> String {
        match slot {
            "module_body" => ["assign", "function", "foreach", "print", "print", "finish"]
                .get(n)
                .unwrap_or(&"finish")
                .to_string(),
            "assignment_target" => "new".into(),
            "assignment_name" => "items".into(),
            "value" => "list".into(),
            "element_count" => "2".into(),
            "element_0" | "element_1" => "number".into(),
            "number" => ["1", "2", "1", "0", "2"].get(n).unwrap_or(&"0").to_string(),
            "function_name" => "first".into(),
            "parameter_count" => "1".into(),
            "parameter_0" => "xs".into(),
            "function_body" => if n == 0 { "foreach" } else { "return" }.into(),
            "loop_variable" => "x".into(),
            "iterable" | "object" => "name".into(),
            "reference" => ["x", "items"].get(n).unwrap_or(&"items").to_string(),
            "loop_body" => ["if", "print", "finish"]
                .get(n)
                .unwrap_or(&"finish")
                .to_string(),
            "condition" => "compare".into(),
            "operator" => "ne".into(),
            "left" => if n == 0 { "name" } else { "string" }.into(),
            "right" => if n == 0 { "number" } else { "string" }.into(),
            "if_body" => "continue".into(),
            "else_branch" => "yes".into(),
            "else_body" => "break".into(),
            "returned" => if n == 0 { "name" } else { "concat" }.into(),
            "string" => if n == 0 { "first" } else { "none" }.into(),
            "printed" => ["index", "call", "concat"]
                .get(n)
                .unwrap_or(&"call")
                .to_string(),
            "index" | "argument_0" => "number".into(),
            "callee" => "first".into(),
            _ => criteria[0].clone(),
        }
    }

    #[tokio::test]
    async fn lua_ruby_and_rust_render_the_shared_productions() {
        let expected = [
            (
                lua::dialect(),
                "local total = 0\nlocal function add(a, b)\n  if b > 0 then\n    return b\n  end\n  return b + 0\nend\nfor i = 0, (0) - 1 do\n  total = 0\n  ::continue_label::\nend\nwhile total > 0 do\n  break\n  ::continue_label::\nend\nprint(add(total, 0))\n",
            ),
            (
                ruby::dialect(),
                "total = 0\ndef add(a, b)\n  if b > 0\n    return b\n  end\n  return b + 0\nend\n(0...0).each do |i|\n  total = 0\nend\nwhile total > 0\n  break\nend\nputs add(total, 0)\n",
            ),
            (
                rust::dialect(),
                "fn add(a: i64, b: i64) -> i64 {\n  if b > 0 {\n    return b;\n  }\n  return b + 0;\n}\nfn main() {\n  let mut total: i64 = 0;\n  for i in 0..0 {\n    total = 0;\n  }\n  while total > 0 {\n    break;\n  }\n  println!(\"{}\", add(total, 0));\n}\n",
            ),
        ];
        for (dialect, expected) in expected {
            let (source, previews) = run(
                &dialect,
                "add numbers and print the total.",
                full_script,
                200,
            )
            .await
            .unwrap();
            assert_eq!(source, expected);
            assert!(
                previews
                    .iter()
                    .any(|preview| preview.contains("__jev_pending__"))
            );
            if has_tool(dialect.id) {
                (dialect.validate)(&source, &Signal::never()).await.unwrap();
            }
        }
    }

    fn has_tool(id: &str) -> bool {
        let tools: &[(&str, &str)] = match id {
            "javascript" | "typescript" => return true,
            "c" => &[("gcc", "--version"), ("clang", "--version")],
            "go" => &[("go", "version")],
            "lua" => &[("luac", "-v"), ("lua", "-v")],
            "ruby" => &[("ruby", "--version")],
            "rust" => &[("rustc", "--version")],
            _ => return false,
        };
        tools.iter().any(|(command, arg)| {
            std::process::Command::new(command)
                .arg(arg)
                .output()
                .is_ok_and(|out| out.status.success())
        })
    }

    #[tokio::test]
    async fn lua_lists_foreach_continue_else_concat_and_indexing() {
        let (source, previews) = run(
            &lua::dialect(),
            "Return the first item of xs or none.",
            lua_script,
            200,
        )
        .await
        .unwrap();
        assert_eq!(
            source,
            "local items = {1, 2}\nlocal function first(xs)\n  for _, x in ipairs(xs) do\n    if x ~= 1 then\n      goto continue_label\n    else\n      break\n    end\n    ::continue_label::\n  end\n  return xs\nend\nfor _, x in ipairs(items) do\n  print(items[(0) + 1])\n  ::continue_label::\nend\nprint(first(2))\nprint(\"first\" .. \"none\")\n"
        );
        assert!(previews.iter().any(|preview| {
            preview.contains("for _, x in ipairs(__jev_pending__) do\n    __jev_pending__\n")
        }));
        assert!(!lua::dialect().typed);
        assert!(lua::dialect().keywords.contains("end"));
        assert!(lua::dialect().keywords.contains("ipairs"));
        if has_tool("lua") {
            (lua::dialect().validate)(&source, &Signal::never())
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn ruby_lists_and_special_rendering() {
        let (source, _) = run(&ruby::dialect(), "Print hello.", list_script, 200)
            .await
            .unwrap();
        assert_eq!(
            source,
            "items = [1, 2]\nputs items[1]\nitems.each do |x|\n  puts x\nend\nputs \"Print\" + \"hello\"\n"
        );
        if has_tool("ruby") {
            (ruby::dialect().validate)(&source, &Signal::never())
                .await
                .unwrap();
        }
        let program = serde_json::from_value(json!({"body": [
            {"kind": "if", "test": {"kind": "hole"}, "body": [], "orelse": []},
            {"kind": "hole"},
            {"kind": "print", "value": {"kind": "string", "value": "#{x}"}},
            {"kind": "assign", "id": "n", "value": {"kind": "number", "value": -1}, "declare": true, "type": "number"}
        ]})).unwrap();
        assert_eq!(
            ruby::render(&program),
            "if __jev_pending__\n  __jev_pending__\nend\n__jev_pending__\nputs \"\\#{x}\"\nn = (-1)\n"
        );
        assert_eq!(
            rust::render(&core::Program::default()),
            "fn main() {\n  __jev_pending__;\n}\n"
        );
    }

    #[tokio::test]
    async fn validators_reject_broken_source_and_honor_cancellation() {
        for (dialect, broken) in [
            (javascript::javascript_dialect(), "let = ;"),
            (javascript::typescript_dialect(), "let = ;"),
            (c::dialect(), "int main(void) { long = ; }"),
            (go::dialect(), "package main\nfunc main( {"),
            (lua::dialect(), "local = \n"),
            (ruby::dialect(), "def add(a, b)\n  if\nend\n"),
            (rust::dialect(), "fn main() { let = ; }"),
        ] {
            if has_tool(dialect.id) {
                let error = (dialect.validate)(broken, &Signal::never())
                    .await
                    .unwrap_err();
                assert!(
                    (matches!(dialect.id, "javascript" | "typescript")
                        || error.message().contains("validation failed")),
                    "{}: {error}",
                    dialect.id
                );
            }
            let controller = jev_sdk::AbortController::new();
            controller.abort("cancelled test");
            let error = (dialect.validate)(broken, &controller.signal())
                .await
                .unwrap_err();
            assert!(matches!(error, jev_sdk::Error::Cancelled { .. }));
        }
        if has_tool("lua") {
            assert!(
                (lua::dialect().validate)(
                    "while true do\n  return 1\n  ::continue_label::\nend\n",
                    &Signal::never()
                )
                .await
                .is_err()
            );
        }
    }

    #[test]
    fn bundled_languages_keep_the_original_order() {
        let dialects = index::bundled_dialects();
        assert_eq!(
            dialects.iter().map(|d| d.id).collect::<Vec<_>>(),
            ["javascript", "typescript", "c", "rust", "go", "lua", "ruby"]
        );
        for dialect in dialects {
            assert!(!dialect.extensions.is_empty());
            assert!(dialect.languages.contains(&dialect.id));
        }
    }

    #[tokio::test]
    async fn literal_and_novel_strings_use_long_task_pieces() {
        for (prompt, expected) in [
            ("Print \"Hello, world!\".", "Hello, world!"),
            ("Print the words banana split.", "split banana"),
        ] {
            let picks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counter = Arc::clone(&picks);
            let (source, _) = run(
                &javascript::javascript_dialect(),
                prompt,
                move |slot, criteria, _| match slot {
                    "module_body" => if criteria.iter().any(|c| c == "finish") {
                        "finish"
                    } else {
                        "print"
                    }
                    .into(),
                    "printed" => "string".into(),
                    "string" => "custom".into(),
                    slot if slot.starts_with("string_token:") => {
                        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        match serde_json::from_str::<String>(&slot[13..])
                            .unwrap()
                            .as_str()
                        {
                            "" => {
                                if expected == "Hello, world!" {
                                    expected
                                } else {
                                    "split"
                                }
                            }
                            "split" => " ",
                            "split " => "banana",
                            _ => "end",
                        }
                        .into()
                    }
                    _ => "finish".into(),
                },
                200,
            )
            .await
            .unwrap();
            assert_eq!(source, format!("console.log({});\n", json!(expected)));
            assert!(picks.load(std::sync::atomic::Ordering::Relaxed) <= 5);
        }
    }

    #[tokio::test]
    async fn random_programs_pass_each_available_language_validator() {
        let rounds = std::env::var("JEV_FUZZ_ROUNDS")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(12);
        for dialect in index::bundled_dialects() {
            if !has_tool(dialect.id) {
                continue;
            }
            let mut built = 0;
            for seed in 1..=rounds {
                let random = Mutex::new(seed.wrapping_mul(7919));
                let provider = ScriptedProvider::responder(Box::new(move |state, questions| {
                    let generation = &state["generation"];
                    let slot = generation["slot"].as_str().unwrap();
                    let keys = questions["selection"]["criteria"]
                        .as_object()
                        .unwrap()
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>();
                    let mut pool = keys.clone();
                    if slot == "module_body" || slot.ends_with("_body") {
                        let lines = generation["partialSource"]
                            .as_str()
                            .unwrap()
                            .split('\n')
                            .count();
                        if lines > 40 && keys.iter().any(|key| key == "finish") {
                            pool = vec!["finish".into()];
                        } else if lines > 14 {
                            pool.retain(|key| {
                                matches!(
                                    key.as_str(),
                                    "print" | "assign" | "return" | "finish" | "break" | "expr"
                                )
                            });
                        }
                    }
                    if slot == "string" {
                        pool.retain(|key| key != "custom");
                    }
                    if slot.starts_with("string_token") {
                        pool = vec!["end".into()];
                    }
                    if generation["constraints"]["depth"].as_u64().unwrap() >= 3 {
                        pool.retain(|key| {
                            !matches!(
                                key.as_str(),
                                "binary" | "compare" | "call" | "list" | "index" | "concat"
                            )
                        });
                    }
                    if pool.is_empty() {
                        pool.clone_from(&keys);
                    }
                    let mut random = random.lock().unwrap();
                    *random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let index = (f64::from(*random) / 4_294_967_296.0 * pool.len() as f64) as usize;
                    let choice = &pool[index];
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
                    2000,
                    &Signal::never(),
                    4,
                    RunContext::default(),
                    None,
                );
                let result = core::generate_program(
                    &dialect,
                    &decisions,
                    json!({"task": {"prompt": "count items and print the total message"}})
                        .as_object()
                        .unwrap(),
                    "content",
                    &GenerateOptions {
                        max_steps: 400,
                        max_bytes: 60_000,
                        ..GenerateOptions::default()
                    },
                )
                .await;
                let source = match result {
                    Ok(source) => source,
                    Err(error)
                        if error.message().contains("budget")
                            || error.message().contains("exhausted") =>
                    {
                        continue;
                    }
                    Err(error) => panic!("{} seed {seed}: {error}", dialect.id),
                };
                built += 1;
                assert!(
                    !source.contains("__jev_pending__"),
                    "{} seed {seed}: {source}",
                    dialect.id
                );
                (dialect.validate)(&source, &Signal::never())
                    .await
                    .unwrap_or_else(|error| {
                        panic!("{} seed {seed}:\n{source}\n{error}", dialect.id)
                    });
            }
            assert!(
                built >= rounds.min(3),
                "{}: only {built} programs built",
                dialect.id
            );
        }
    }
}
