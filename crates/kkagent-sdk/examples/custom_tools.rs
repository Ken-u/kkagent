//! A complete embedding example: two custom tools, a model, one conversation.
//!
//! Run against a real endpoint:
//!
//! ```bash
//! KKAGENT_SDK_BASE_URL=https://api.openai.com \
//! KKAGENT_SDK_API_KEY=sk-... \
//! KKAGENT_SDK_MODEL=gpt-4o-mini \
//!   cargo run -p kkagent-sdk --example custom_tools
//! ```
//!
//! Without those variables the example explains what it needs and exits 0, so
//! `cargo test`/CI never depends on the network.

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use async_trait::async_trait;
use kkagent_sdk::{
    schema, Agent, ApprovalHandler, ApprovalOutcome, Event, ModelBuilder, ModelSpec,
    PermissionMode, ProviderSpec, Tool, ToolContext, ToolOutput,
};
use serde_json::Value;

/// A read-only tool the SDK knows nothing about: rolls dice.
struct RollDice {
    rolls: AtomicUsize,
}

#[async_trait]
impl Tool for RollDice {
    fn name(&self) -> &str {
        "roll_dice"
    }

    fn description(&self) -> &str {
        "Roll a six-sided die and return the result. Use it whenever the user asks \
         for a random number."
    }

    fn read_only(&self) -> bool {
        true
    }

    fn parameters_schema(&self) -> Value {
        schema!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }

    async fn execute(&self, _input: Value, _ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
        let n = self.rolls.fetch_add(1, Ordering::SeqCst);
        // Deterministic so the example's assertions are stable; a real tool
        // would use a RNG.
        let face = (n % 6) + 1;
        Ok(ToolOutput::success(format!("You rolled a {face}.")))
    }
}

/// A mutating tool: appends a line to a notes file in the workspace.
struct AppendNote;

#[async_trait]
impl Tool for AppendNote {
    fn name(&self) -> &str {
        "append_note"
    }

    fn description(&self) -> &str {
        "Append one line of text to notes.txt in the workspace."
    }

    fn parameters_schema(&self) -> Value {
        schema!({
            "type": "object",
            "properties": {
                "text": {"type": "string", "description": "Line to append"}
            },
            "required": ["text"]
        })
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
        let text = input
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("`text` is required"))?;
        let path = ctx.working_dir.join("notes.txt");
        let mut existing = std::fs::read_to_string(&path).unwrap_or_default();
        existing.push_str(text);
        existing.push('\n');
        std::fs::write(&path, existing)?;
        Ok(ToolOutput::success(format!(
            "Appended to {}",
            path.display()
        )))
    }
}

/// Approve everything, printing what was asked. A real application would show a
/// dialog instead.
struct PrintApprovals;

#[async_trait]
impl ApprovalHandler for PrintApprovals {
    async fn approve(&self, request: &kkagent_sdk::ApprovalRequest) -> ApprovalOutcome {
        println!("  [approval] {} -> {}", request.tool_name, request.action);
        ApprovalOutcome::Approve
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (Ok(base_url), Ok(api_key), Ok(model)) = (
        std::env::var("KKAGENT_SDK_BASE_URL"),
        std::env::var("KKAGENT_SDK_API_KEY"),
        std::env::var("KKAGENT_SDK_MODEL"),
    ) else {
        println!(
            "Set KKAGENT_SDK_BASE_URL, KKAGENT_SDK_API_KEY and KKAGENT_SDK_MODEL to run \
             this example against a real endpoint."
        );
        return Ok(());
    };

    let config = ModelBuilder::new()
        .provider(ProviderSpec::new("gateway", "openai", api_key).with_base_url(base_url))
        .model(
            ModelSpec::new("demo", "gateway", model)
                .with_context_window(128_000)
                .with_max_output(2_048)
                .with_capabilities(["tool_use"]),
        )
        .build()?;

    let agent = Agent::builder(config)
        .working_dir(std::env::current_dir()?)
        .tool(Arc::new(RollDice {
            rolls: AtomicUsize::new(0),
        }))
        .tool(Arc::new(AppendNote))
        .permission_mode(PermissionMode::Manual)
        .approvals(PrintApprovals)
        .system_prompt(
            "You are a terse assistant embedded in another program. Use the tools \
             you are given instead of guessing.",
        )
        .build()
        .await?;

    println!("tools: {:?}", agent.tool_names());

    let mut conversation = agent.conversation();
    let mut streaming = String::new();
    let output = conversation
        .send_with(
            "Roll a die, then append the result to the notes as a line like \
             'roll: 4'.",
            |event| match event {
                Event::Text(text) => {
                    streaming.push_str(text);
                    print!("{text}");
                }
                Event::ToolCall { name, input, .. } => {
                    println!("\n  [tool] {name} {input}");
                }
                Event::ToolResult {
                    name,
                    output,
                    is_error,
                    ..
                } => println!("  [result] {name} err={is_error}: {output}"),
                _ => {}
            },
        )
        .await?;

    println!("\n\nfinal text: {}", output.text);
    println!("tool calls: {}", output.tool_calls.len());
    println!("usage: {:?}", conversation.usage());

    // A second turn on the same conversation sees the first one's history.
    let follow_up = conversation
        .send("How many dice have you rolled so far?")
        .await?;
    println!("\nfollow-up: {}", follow_up.text);

    Ok(())
}
