use jev_sdk::testing::{self, ScriptedProvider};
use jev_sdk::{
    DecisionSession, Error, RunLimits, RunResourceOptions, SessionOptions, Slot, TreeOptions,
    TreeOutcome, tree,
};
use serde::Serialize;
use serde_json::json;

#[derive(Serialize)]
struct FamilyTree {
    name: &'static str,
    children: Vec<FamilyTree>,
}

fn family(index: usize, generation: usize, generations: usize) -> Slot<FamilyTree> {
    let names = ["Oak", "Birch", "Cedar", "Elm", "Ash", "Pine"];
    let name = names[index % names.len()];
    let mut productions = vec![tree::complete(
        "leaf",
        "Record this person without descendants",
        move || async move {
            Ok(FamilyTree {
                name,
                children: Vec::new(),
            })
        },
    )];
    if generation < generations {
        productions.push(tree::branch(
            "descendants",
            "Add two descendants",
            move || async move {
                Ok([
                    (
                        "first".to_owned(),
                        family(index * 2 + 1, generation + 1, generations),
                    ),
                    (
                        "second".to_owned(),
                        family(index * 2 + 2, generation + 1, generations),
                    ),
                ]
                .into_iter()
                .collect())
            },
            move |mut children| async move {
                let first = children
                    .shift_remove("first")
                    .ok_or_else(|| Error::failed("Missing first descendant."))?;
                let second = children
                    .shift_remove("second")
                    .ok_or_else(|| Error::failed("Missing second descendant."))?;
                Ok(FamilyTree {
                    name,
                    children: vec![first, second],
                })
            },
        ));
    }
    Slot {
        id: format!("person-{index}-{generation}"),
        description: format!("Family member in generation {generation}"),
        productions,
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let provider = ScriptedProvider::repeating(testing::response(json!({
        "selection": testing::choice_answer("descendants", &[("leaf", 0.0), ("descendants", 1.0)])
    })));
    let session = DecisionSession::new(
        provider,
        SessionOptions {
            resources: RunResourceOptions {
                concurrency: Some(2),
                limits: Some(RunLimits {
                    decisions: 3,
                    nodes: 64,
                }),
                ..RunResourceOptions::default()
            },
            ..SessionOptions::default()
        },
    );
    match tree::run_tree(
        family(0, 0, 2),
        &session,
        TreeOptions {
            max_slots: 64,
            ..TreeOptions::default()
        },
    )
    .await
    {
        TreeOutcome::Completed(tree) if tree.children.len() == 2 => {
            println!("{}", serde_json::to_string(&tree)?);
            Ok(())
        }
        TreeOutcome::Completed(_) => Err("The root must include descendants.".into()),
        TreeOutcome::Invalid(reason) => Err(reason.into()),
        TreeOutcome::Failed(error) => Err(error.into()),
    }
}
