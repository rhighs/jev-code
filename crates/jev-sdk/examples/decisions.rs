use std::sync::Arc;

use jev_sdk::{
    ClientConfig, Criteria, DecisionSession, JsonObject, RunLimits, RunResourceOptions,
    SessionOptions, TypeSafeClient, WaveQuestion,
};
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let session = DecisionSession::new(
        Arc::new(TypeSafeClient::new(ClientConfig::default())?),
        SessionOptions {
            resources: RunResourceOptions {
                limits: Some(RunLimits {
                    decisions: 32,
                    nodes: 128,
                }),
                concurrency: Some(2),
                timeout_ms: Some(30_000),
                ..RunResourceOptions::default()
            },
            ..SessionOptions::default()
        },
    );
    let state: JsonObject = [("ticket".to_owned(), json!("I was charged twice"))]
        .into_iter()
        .collect();
    let criteria: Criteria = [
        ("refund".to_owned(), "Money should be returned".to_owned()),
        ("investigate".to_owned(), "Needs more evidence".to_owned()),
    ]
    .into_iter()
    .collect();
    let choice = session
        .choose(&state, "Choose the next action", &criteria)
        .await?;
    println!("{} {}", choice.value, choice.probability);
    let probability = session
        .probability(&state, "This is a duplicate charge")
        .await?;
    println!("{}", probability.value);
    let score = session
        .score(
            &state,
            "How urgent is this ticket?",
            &[
                "low".to_owned(),
                "normal".to_owned(),
                "high".to_owned(),
                "urgent".to_owned(),
            ],
        )
        .await?;
    println!("{}", score.expected);
    let questions = [("next".to_owned(), "Choose the next action".to_owned())]
        .into_iter()
        .collect();
    let many = session.choose_many(&state, &questions, &criteria).await?;
    println!("{:?}", many.value);
    let wave = [(
        "next".to_owned(),
        WaveQuestion {
            instruction: "Choose the next action".to_owned(),
            criteria,
        },
    )]
    .into_iter()
    .collect();
    let answers = session.choose_wave(&state, &wave).await?;
    println!("{:?}", answers.value);
    Ok(())
}
