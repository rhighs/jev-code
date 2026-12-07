use jev_sdk::testing::{self, ScriptedProvider};
use jev_sdk::{DecisionSession, JsonObject, Route, Router, SessionOptions};
use serde_json::json;

struct Queue {
    priority: u8,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let support = Router::new(
        [
            ("billing", "Invoices, refunds, and payment questions", 2),
            ("account", "Sign-in and account access problems", 1),
            ("product", "Questions about using the product", 3),
        ]
        .into_iter()
        .map(|(key, description, priority)| {
            (
                key.to_owned(),
                Route {
                    description: description.to_owned(),
                    value: Queue { priority },
                },
            )
        })
        .collect(),
    )?;
    let provider = ScriptedProvider::new(vec![testing::response(json!({
        "selection": testing::choice_answer("account", &[("billing", 0.0), ("account", 1.0), ("product", 0.0)])
    }))]);
    let session = DecisionSession::new(provider, SessionOptions::default());
    let state: JsonObject = [(
        "subject".to_owned(),
        json!("Locked out after changing phones"),
    )]
    .into_iter()
    .collect();
    let selected = support
        .select(
            &session,
            &state,
            "Choose the support queue that owns this request.",
        )
        .await?;
    println!("{}: priority {}", selected.key, selected.value.priority);
    Ok(())
}
