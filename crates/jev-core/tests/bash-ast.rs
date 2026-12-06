#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use jev_core::bash_ast::{
        BashAst, BinaryOperator, Redirect, RedirectOperator, generate_bash_ast, render_bash_ast,
        validate_bash_source,
    };
    use jev_core::decisions::{Decisions, State};
    use jev_core::generation::GenerateOptions;
    use jev_core::run_context::RunContext;
    use jev_core::types::{DecisionEventData, Decoder};
    use jev_sdk::testing::{self, ScriptedProvider};
    use jev_sdk::{AbortController, Signal};
    use serde_json::json;

    fn command(program: &str, args: &[&str]) -> BashAst {
        BashAst::Command {
            program: program.into(),
            args: args.iter().map(|arg| (*arg).into()).collect(),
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

    fn make_decisions(
        provider: Arc<ScriptedProvider>,
        signal: &Signal,
        max_requests: u64,
    ) -> Decisions {
        Decisions::new(
            provider,
            max_requests,
            signal,
            4,
            RunContext::default(),
            None,
        )
    }

    fn scripted(
        script: impl Fn(&str, &[String], usize) -> String + Send + Sync + 'static,
    ) -> Arc<ScriptedProvider> {
        let seen = Mutex::new(HashMap::<String, usize>::new());
        ScriptedProvider::responder(Box::new(move |state, questions| {
            let slot = state["generation"]["slot"].as_str().unwrap();
            assert_eq!(state["generation"]["phase"], "bash_ast");
            let criteria = questions["selection"]["criteria"].as_object().unwrap();
            let mut seen = seen.lock().unwrap();
            let n = seen.entry(slot.into()).or_default();
            let keys = criteria.keys().cloned().collect::<Vec<_>>();
            let answer = script(slot, &keys, *n);
            *n += 1;
            let quoted = json!(answer).to_string();
            let choice = keys
                .iter()
                .find(|key| **key == answer)
                .or_else(|| {
                    criteria
                        .iter()
                        .find(|(_, value)| **value == answer || **value == quoted)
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
        }))
    }

    fn make_options() -> GenerateOptions {
        GenerateOptions {
            max_steps: 128,
            max_bytes: 20_000,
            ..GenerateOptions::default()
        }
    }

    fn state(prompt: &str) -> State {
        json!({"task": {"prompt": prompt}})
            .as_object()
            .unwrap()
            .clone()
    }

    #[tokio::test]
    async fn rendering_quotes_words_and_validates_without_running_commands() {
        let tree = binary(
            BinaryOperator::And,
            command("printf", &["hello ' world", "$(exit 1)"]),
            BashAst::Command {
                program: "cat".into(),
                args: vec!["a b.txt".into()],
                redirects: vec![Redirect {
                    operator: RedirectOperator::Output,
                    path: "out.txt".into(),
                }],
            },
        );
        let source = render_bash_ast(&tree).unwrap();
        assert_eq!(
            source,
            "'printf' 'hello '\\'' world' '$(exit 1)' && 'cat' 'a b.txt' > 'out.txt'"
        );
        validate_bash_source(&source, &Signal::never())
            .await
            .unwrap();
        for tree in [
            command("", &[]),
            command("x\0", &[]),
            command("x", &["\0"]),
            BashAst::Command {
                program: "x".into(),
                args: Vec::new(),
                redirects: vec![Redirect {
                    operator: RedirectOperator::Input,
                    path: "\0".into(),
                }],
            },
        ] {
            assert_eq!(
                render_bash_ast(&tree).unwrap_err().message(),
                "Invalid Bash AST word."
            );
        }
        assert_eq!(
            render_bash_ast(&BashAst::Literal {
                source: "echo $HOME".into()
            })
            .unwrap(),
            "echo $HOME"
        );
        let missing = tempfile::tempdir()
            .unwrap()
            .path()
            .join("must-not-be-created");
        validate_bash_source(&format!("touch '{}'", missing.display()), &Signal::never())
            .await
            .unwrap();
        assert!(!missing.exists());
    }

    #[tokio::test]
    async fn grouping_preserves_mixed_connector_meaning() {
        let command = |value| command("echo", &[value]);
        let trees = [
            (
                binary(
                    BinaryOperator::And,
                    binary(BinaryOperator::Or, command("a"), command("b")),
                    command("c"),
                ),
                "{ 'echo' 'a' || 'echo' 'b'; } && 'echo' 'c'",
            ),
            (
                binary(
                    BinaryOperator::Pipe,
                    binary(BinaryOperator::And, command("a"), command("b")),
                    command("c"),
                ),
                "{ 'echo' 'a' && 'echo' 'b'; } | 'echo' 'c'",
            ),
            (
                binary(
                    BinaryOperator::Or,
                    binary(BinaryOperator::Sequence, command("a"), command("b")),
                    command("c"),
                ),
                "{ 'echo' 'a' ; 'echo' 'b'; } || 'echo' 'c'",
            ),
        ];
        for (tree, expected) in trees {
            let source = render_bash_ast(&tree).unwrap();
            assert_eq!(source, expected);
            validate_bash_source(&source, &Signal::never())
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn validation_rejects_bad_syntax_and_cancellation() {
        assert!(
            validate_bash_source("printf '", &Signal::never())
                .await
                .unwrap_err()
                .message()
                .contains("Bash AST syntax validation failed")
        );
        let controller = AbortController::new();
        controller.abort("cancelled test");
        assert!(matches!(
            validate_bash_source("echo hi", &controller.signal())
                .await
                .unwrap_err(),
            jev_sdk::Error::Cancelled { .. }
        ));
    }

    #[tokio::test]
    async fn file_plans_cover_every_supported_runtime_and_exact_commands() {
        for (file, expected) in [
            ("main.py", "'python3' 'main.py'"),
            ("main.js", "'node' 'main.js'"),
            ("main.mjs", "'node' 'main.mjs'"),
            ("main.cjs", "'node' 'main.cjs'"),
            ("main.ts", "'node' '--experimental-strip-types' 'main.ts'"),
            ("main.sh", "'bash' 'main.sh'"),
            ("main.rb", "'ruby' 'main.rb'"),
            ("main.lua", "'lua' 'main.lua'"),
            ("main.go", "'go' 'run' 'main.go'"),
            ("src/main.c", "'gcc' '-o' 'main' 'src/main.c' && './main'"),
            (
                "src/main.rs",
                "'rustc' '-o' 'main' 'src/main.rs' && './main'",
            ),
        ] {
            let provider = scripted(|_, _, _| "plan_0".into());
            let decisions = make_decisions(Arc::clone(&provider), &Signal::never(), 10);
            let source = generate_bash_ast(
                &decisions,
                &state(&format!("Run {file}.")),
                "command",
                &make_options(),
            )
            .await
            .unwrap();
            assert_eq!(source, expected);
            assert_eq!(decisions.requests(), 1);
            let calls = provider.requests();
            assert_eq!(calls[0].0["generation"]["slot"], "plan");
            assert_eq!(calls[0].1["selection"]["type"], "choice");
        }
        let provider = scripted(|_, _, _| "plan_0".into());
        let source = generate_bash_ast(
            &make_decisions(provider, &Signal::never(), 10),
            &state("Check with `cargo test` then `printf ok`."),
            "command",
            &make_options(),
        )
        .await
        .unwrap();
        assert_eq!(source, "cargo test");
    }

    #[tokio::test]
    async fn plans_collect_task_updates_recent_paths_and_workspace_files() {
        for state in [
            json!({"task": {"prompt": "Verify", "updates": ["Run main.rb"]}}),
            json!({"task": {"prompt": "Verify"}, "recent": [{"args": {"path": "main.rb"}}]}),
            json!({"task": {"prompt": "Verify"}, "workspace": {"files": ["main.rb", "main.rb"]}}),
        ] {
            let provider = scripted(|_, _, _| "plan_0".into());
            let source = generate_bash_ast(
                &make_decisions(provider, &Signal::never(), 10),
                state.as_object().unwrap(),
                "command",
                &make_options(),
            )
            .await
            .unwrap();
            assert_eq!(source, "'ruby' 'main.rb'");
        }
        let provider = scripted(|_, _, _| "plan_0".into());
        let source = generate_bash_ast(
            &make_decisions(provider, &Signal::never(), 10),
            &state("Run `main.py`."),
            "command",
            &make_options(),
        )
        .await
        .unwrap();
        assert_eq!(source, "'python3' 'main.py'");
    }

    #[tokio::test]
    async fn composing_uses_tree_slots_and_preserves_partial_previews() {
        let provider = scripted(|slot, _, n| match slot {
            "plan" => "compose".into(),
            "program" => "printf".into(),
            "argument" => if n == 0 { "hello world" } else { "END" }.into(),
            "connector" => "END".into(),
            _ => panic!("Unexpected slot {slot}"),
        });
        let updates = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&updates);
        let options = GenerateOptions {
            on_text: Some(Arc::new(move |update| {
                captured.lock().unwrap().push(update);
                Box::pin(async { Ok(()) })
            })),
            ..make_options()
        };
        let decisions = make_decisions(Arc::clone(&provider), &Signal::never(), 50);
        let events = Arc::new(Mutex::new(Vec::<DecisionEventData>::new()));
        let captured = Arc::clone(&events);
        let decisions = decisions.observe(Arc::new(move |event| {
            captured.lock().unwrap().push(event);
            Box::pin(async { Ok(()) })
        }));
        let source = generate_bash_ast(
            &decisions,
            &state("Print 'hello world'."),
            "command",
            &options,
        )
        .await
        .unwrap();
        assert_eq!(source, "'printf' 'hello world'");
        let calls = provider.requests();
        assert_eq!(
            calls
                .iter()
                .map(|(state, _)| state["generation"]["slot"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["program", "argument", "argument", "connector"]
        );
        assert_eq!(
            calls[2].0["generation"]["partialAst"]["args"],
            json!(["hello world"])
        );
        assert_eq!(calls[0].0["generation"]["tokens"][0], "python3");
        let updates = updates.lock().unwrap();
        assert!(
            updates
                .iter()
                .any(|update| !update.done && update.value == "'printf'")
        );
        assert!(
            updates
                .iter()
                .any(|update| !update.done && update.value == source)
        );
        let final_update = updates.last().unwrap();
        assert!(final_update.done);
        assert_eq!(final_update.value, source);
        let progress = final_update.progress.as_ref().unwrap();
        assert_eq!(progress.decoder, Decoder::Ast);
        assert_eq!(progress.step, 5);
        assert!(progress.ast.is_none());
        let events = events.lock().unwrap();
        assert_eq!(events.len(), calls.len());
        assert_eq!(decisions.requests(), events.len() as u64);
        assert_eq!(events[0].identity.field.as_deref(), Some("command"));
        assert_eq!(events[0].identity.phase.as_deref(), Some("bash_ast"));
        assert_eq!(events[0].identity.slot.as_deref(), Some("program"));
        assert!(events.iter().all(|event| event.choice.is_some()
            && event.confidence == Some(0.9)
            && event.options.is_some()));
    }

    #[tokio::test]
    async fn redirect_singleton_paths_take_no_decision_request() {
        let provider = scripted(|slot, _, n| match slot {
            "program" => "printf".into(),
            "argument" => if n == 0 { "hello" } else { "END" }.into(),
            "connector" => if n == 0 { "output" } else { "END" }.into(),
            _ => panic!("Unexpected slot {slot}"),
        });
        let decisions = make_decisions(Arc::clone(&provider), &Signal::never(), 50);
        let source = generate_bash_ast(
            &decisions,
            &state("Print hello"),
            "command",
            &make_options(),
        )
        .await
        .unwrap();
        assert_eq!(source, "'printf' 'hello' > '/dev/null'");
        assert_eq!(decisions.requests(), 5);
        assert!(
            !provider
                .requests()
                .iter()
                .any(|(state, _)| state["generation"]["slot"] == "redirect_path")
        );
    }

    #[tokio::test]
    async fn connectors_and_redirects_assemble_in_the_original_order() {
        let provider = scripted(|slot, _, n| match slot {
            "plan" => "compose".into(),
            "program" => if n == 0 { "cat" } else { "echo" }.into(),
            "argument" => "END".into(),
            "connector" => ["output", "append", "input", "and", "END"][n].into(),
            "redirect_path" => "out.txt".into(),
            _ => panic!("Unexpected slot {slot}"),
        });
        let source = generate_bash_ast(
            &make_decisions(provider, &Signal::never(), 60),
            &state("Use out.txt."),
            "command",
            &make_options(),
        )
        .await
        .unwrap();
        assert_eq!(
            source,
            "'cat' > 'out.txt' >> 'out.txt' < 'out.txt' && 'echo'"
        );
        let provider = scripted(|slot, _, n| match slot {
            "program" => ["echo", "cat", "cat"][n].into(),
            "argument" => "END".into(),
            "connector" => ["and", "pipe", "END"][n].into(),
            _ => panic!("Unexpected slot {slot}"),
        });
        let source = generate_bash_ast(
            &make_decisions(provider, &Signal::never(), 60),
            &state("Run a chain."),
            "command",
            &make_options(),
        )
        .await
        .unwrap();
        assert_eq!(source, "'echo' && { 'cat' | 'cat'; }");
    }

    #[tokio::test]
    async fn generation_limits_stop_steps_bytes_arguments_connectors_and_requests() {
        let provider = scripted(|slot, _, _| match slot {
            "program" => "echo".into(),
            "argument" | "connector" => "END".into(),
            _ => "compose".into(),
        });
        let error = generate_bash_ast(
            &make_decisions(provider, &Signal::never(), 50),
            &state("Run."),
            "command",
            &GenerateOptions {
                max_steps: 1,
                ..make_options()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.message(), "Bash AST production budget exhausted.");
        let provider = scripted(|_, _, _| "plan_0".into());
        let error = generate_bash_ast(
            &make_decisions(provider, &Signal::never(), 50),
            &state("Run main.py."),
            "command",
            &GenerateOptions {
                max_bytes: 2,
                ..make_options()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.message(), "Bash AST exceeds its source byte budget.");
        let provider = scripted(|slot, keys, _| {
            if slot == "program" {
                "echo".into()
            } else {
                keys[0].clone()
            }
        });
        let error = generate_bash_ast(
            &make_decisions(provider, &Signal::never(), 60),
            &state("Run."),
            "command",
            &make_options(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.message(), "Bash AST argument budget exhausted.");
        for connector in ["output", "pipe"] {
            let provider = scripted(move |slot, _, _| match slot {
                "program" => "echo".into(),
                "argument" => "END".into(),
                "connector" => connector.into(),
                _ => panic!("Unexpected slot {slot}"),
            });
            let error = generate_bash_ast(
                &make_decisions(provider, &Signal::never(), 60),
                &state("Run."),
                "command",
                &make_options(),
            )
            .await
            .unwrap_err();
            assert_eq!(error.message(), "Bash AST connector budget exhausted.");
        }
        let provider = scripted(|_, _, _| "plan_0".into());
        assert!(
            generate_bash_ast(
                &make_decisions(provider, &Signal::never(), 0),
                &state("Run main.py."),
                "command",
                &make_options()
            )
            .await
            .unwrap_err()
            .is_limit()
        );
    }

    #[tokio::test]
    async fn oversized_requests_invalid_plans_and_observer_errors_are_not_ignored() {
        let provider = scripted(|_, _, _| "plan_0".into());
        let input = state(&format!("Run `{}`.", "x".repeat(30_000)));
        assert_eq!(
            generate_bash_ast(
                &make_decisions(provider, &Signal::never(), 50),
                &input,
                "command",
                &make_options()
            )
            .await
            .unwrap_err()
            .message(),
            "Bash AST decision exceeds the request budget."
        );
        let provider = scripted(|_, _, _| "plan_0".into());
        assert!(
            generate_bash_ast(
                &make_decisions(provider, &Signal::never(), 50),
                &state("Run `printf '`."),
                "command",
                &make_options()
            )
            .await
            .unwrap_err()
            .message()
            .contains("syntax validation failed")
        );
        let provider = scripted(|_, _, _| "plan_0".into());
        let decisions = make_decisions(provider, &Signal::never(), 50).observe(Arc::new(|_| {
            Box::pin(async { Err(jev_sdk::Error::failed("observer failed")) })
        }));
        assert_eq!(
            generate_bash_ast(
                &decisions,
                &state("Run main.py."),
                "command",
                &make_options()
            )
            .await
            .unwrap_err()
            .message(),
            "observer failed"
        );
        let provider = scripted(|_, _, _| "plan_0".into());
        let options = GenerateOptions {
            on_text: Some(Arc::new(|_| {
                Box::pin(async { Err(jev_sdk::Error::failed("text observer failed")) })
            })),
            ..make_options()
        };
        assert_eq!(
            generate_bash_ast(
                &make_decisions(provider, &Signal::never(), 50),
                &state("Run main.py."),
                "command",
                &options
            )
            .await
            .unwrap_err()
            .message(),
            "text observer failed"
        );
        let controller = AbortController::new();
        controller.abort("cancelled test");
        let provider = scripted(|_, _, _| "plan_0".into());
        assert!(matches!(
            generate_bash_ast(
                &make_decisions(provider, &controller.signal(), 50),
                &state("Run main.py."),
                "command",
                &make_options()
            )
            .await
            .unwrap_err(),
            jev_sdk::Error::Cancelled { .. }
        ));
    }

    #[test]
    fn ast_json_uses_the_original_shape() {
        let value = json!({"type": "binary", "operator": "||", "left": {"type": "literal", "source": "echo yes"}, "right": {"type": "command", "program": "cat", "args": [], "redirects": [{"operator": "<", "path": "file"}]}});
        let ast: BashAst = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(ast).unwrap(), value);
        assert!(
            serde_json::from_value::<BashAst>(
                json!({"type": "binary", "operator": "?", "left": {}, "right": {}})
            )
            .is_err()
        );
    }

    #[test]
    fn public_types_and_generation_futures_are_send() {
        fn assert_send<T: Send>(_: T) {}
        let decisions = make_decisions(scripted(|_, _, _| "plan_0".into()), &Signal::never(), 50);
        let state = state("Run main.py.");
        let options = make_options();
        assert_send(generate_bash_ast(&decisions, &state, "command", &options));
        assert_send(command("echo", &["hello"]));
        assert_send(validate_bash_source("echo hi", &Signal::never()));
    }
}
