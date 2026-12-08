use jev_sdk::client::ApiError;
use std::sync::{Arc, Mutex, PoisonError};

use jev_core::decisions::{Decisions, State};
use jev_core::generation::GenerateOptions;
use jev_core::run_context::RunContext;
use jev_sdk::signal::Signal;
use jev_sdk::testing::{self, ScriptedProvider};
use serde_json::{Value, json};

pub fn options() -> GenerateOptions {
    GenerateOptions {
        max_steps: 200,
        max_bytes: 8000,
        ..GenerateOptions::default()
    }
}

pub fn state(prompt: &str) -> State {
    json!({ "task": { "prompt": prompt, "turn": 1, "updates": [] } })
        .as_object()
        .cloned()
        .unwrap_or_default()
}

pub fn decisions(provider: Arc<ScriptedProvider>, context: &RunContext) -> Decisions {
    Decisions::new(provider, 400, &Signal::never(), 4, context.clone(), None)
}

pub fn provider(script: Vec<Value>) -> Arc<ScriptedProvider> {
    let script = Mutex::new(script);
    ScriptedProvider::responder(Box::new(move |state, questions| {
        let mut script = script.lock().unwrap_or_else(PoisonError::into_inner);
        let mut answers = serde_json::Map::new();
        for (key, question) in questions
            .as_object()
            .ok_or_else(|| ApiError::Config("Invalid fixture questions".to_owned()))?
        {
            let generation = &state["generation"];
            let slot = if key == "selection" || question["type"] == "score" {
                generation["slot"].as_str().unwrap_or_default()
            } else {
                key
            };
            let entry = script
                .iter()
                .position(|entry| {
                    entry.get("slot").is_none_or(|value| *value == slot)
                        && (entry.get("slot").is_none()
                            || entry.get("unit") == generation.get("unit"))
                        && entry
                            .get("candidate")
                            .is_none_or(|candidate| Some(candidate) == generation.get("candidate"))
                })
                .ok_or_else(|| {
                    ApiError::Config(format!("Missing fixture for {slot}: {generation}"))
                })?;
            let entry = if script[entry]["once"] == true {
                script.remove(entry)
            } else {
                script[entry].clone()
            };
            if question["type"] == "score" {
                answers.insert(
                    key.clone(),
                    testing::score_answer(
                        &jev_core::python_search::RUBRIC,
                        entry["score"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_f64)
                            .collect::<Vec<_>>()
                            .as_slice(),
                    ),
                );
                continue;
            }
            let criteria = question["criteria"]
                .as_object()
                .ok_or_else(|| ApiError::Config("Invalid fixture criteria".to_owned()))?;
            let label = |answer: &Value| {
                if let Some(value) = answer.get("value") {
                    criteria
                        .iter()
                        .find(|(_, candidate)| {
                            *candidate == value
                                || serde_json::from_str::<Value>(
                                    candidate.as_str().unwrap_or_default(),
                                )
                                .ok()
                                .as_ref()
                                    == Some(value)
                        })
                        .map(|(key, _)| key.clone())
                        .ok_or_else(|| {
                            ApiError::Config(format!(
                                "Missing terminal {value} for {slot}: {criteria:?}"
                            ))
                        })
                } else {
                    answer
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| ApiError::Config("Invalid fixture answer".to_owned()))
                }
            };
            let chosen = label(&entry["answer"])?;
            if !criteria.contains_key(&chosen) {
                return Err(ApiError::Config(format!(
                    "Unavailable {chosen} for {slot}: {criteria:?}"
                )));
            }
            let other = entry.get("runnerUp").map(label).transpose()?;
            let distribution: Vec<(&str, f64)> = criteria
                .keys()
                .map(|key| {
                    (
                        key.as_str(),
                        if *key == chosen {
                            if other.is_some() { 0.51 } else { 1.0 }
                        } else if other.as_ref() == Some(key) {
                            0.49
                        } else {
                            0.0
                        },
                    )
                })
                .collect();
            answers.insert(key.clone(), testing::choice_answer(&chosen, &distribution));
        }
        Ok(testing::response(Value::Object(answers)))
    }))
}
