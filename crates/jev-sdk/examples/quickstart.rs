use std::sync::Arc;

use jev_sdk::{
    ClientConfig, DecisionSession, JsonObject, Route, Router, SessionOptions, TypeSafeClient,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let router = Router::new(
        [
            (
                "inspect".to_owned(),
                Route {
                    description: "Read state".to_owned(),
                    value: "read",
                },
            ),
            (
                "modify".to_owned(),
                Route {
                    description: "Change state".to_owned(),
                    value: "write",
                },
            ),
        ]
        .into_iter()
        .collect(),
    )?;
    let session = DecisionSession::new(
        Arc::new(TypeSafeClient::new(ClientConfig::default())?),
        SessionOptions::default(),
    );
    let state: JsonObject = [("request".to_owned(), "Show the current status".into())]
        .into_iter()
        .collect();
    let selected = router
        .select(&session, &state, "Choose the application route.")
        .await?;
    println!("{} {}", selected.key, selected.value);
    Ok(())
}
