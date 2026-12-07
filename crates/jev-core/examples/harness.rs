use std::sync::Arc;

use jev_core::harness::{Harness, HarnessOptions};
use jev_core::types::{Field, Fields, Tool, ToolEffect, ToolResult};
use jev_sdk::{ClientConfig, TypeSafeClient};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let provider = Arc::new(TypeSafeClient::new(ClientConfig::default())?);
    let mut options = HarnessOptions::new(".", provider);
    options.max_turns = 12;
    options.max_requests = 128;
    options.max_run_ms = 60_000;
    options.on_event = Some(Arc::new(|event| {
        Box::pin(async move {
            eprintln!("{}", serde_json::to_string(&event)?);
            Ok(())
        })
    }));
    let mut harness = Harness::new(options)?;
    let fields: Fields = [("text".to_owned(), Field::string("Text to record"))]
        .into_iter()
        .collect();
    harness.register_tool(Tool {
        name: "note".to_owned(),
        description: "Record a short note".to_owned(),
        fields,
        effect: ToolEffect::Read,
        handler: Arc::new(|args, _context| {
            Box::pin(async move { Ok(ToolResult::ok(args["text"].as_str().unwrap_or_default())) })
        }),
    })?;
    let result = harness
        .run("Inspect this repo and suggest a small cleanup.", None)
        .await?;
    println!("{:?} {}", result.status, result.summary);
    Ok(())
}
