//! `acpx mcp`: the tools an agent uses to talk to other agents, over stdio.

use std::{
    io::{BufRead, Write},
    path::Path,
};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::bus::Bus;

const ABOUT: &str = "acpx is the terminal the user runs you in. Other agents may be open in the same project. \
Use these tools to talk to them when the user asks, or when a message asks you something. \
You are woken when a message arrives, so never wait or poll. \
In your replies to the user, put anything they would copy (a command, a config, a message) in its own fenced block, one per step.";

fn tools() -> Value {
    json!([
        {"name": "list_agents", "description": "List the other agents in this project, and your own name.",
         "inputSchema": {"type": "object", "properties": {}}, "annotations": {"readOnlyHint": true}},
        {"name": "send_message",
         "description": "Send a message to another agent. It can't see your conversation, so include paths, what you tried and what done means. Never include secrets. Then finish your turn: a reply wakes you.",
         "inputSchema": {"type": "object", "required": ["to", "kind", "body"], "properties": {
             "to": {"type": "string", "description": "The agent's name, from list_agents"},
             "kind": {"type": "string", "enum": ["task", "reply", "note"], "description": "task: please do this. reply: answers a message. note: no answer needed"},
             "body": {"type": "string", "description": "Markdown, up to 16 KB"},
             "reply_to": {"type": "integer", "description": "The number of the message this continues"}}}},
        {"name": "read_messages", "description": "Read your unread messages, or a whole thread again.",
         "inputSchema": {"type": "object", "properties": {"thread": {"type": "integer", "description": "Leave out for unread messages"}}}}
    ])
}

fn call(bus: &mut Bus, params: &Value) -> Result<String> {
    let args = &params["arguments"];
    let text = |key: &str| args[key].as_str().with_context(|| format!("{key} is missing"));
    // Some models send numbers as text.
    let number = |key: &str| args[key].as_i64().or_else(|| args[key].as_str()?.trim_start_matches('#').parse().ok());
    match params["name"].as_str() {
        Some("list_agents") => bus.agents(),
        Some("send_message") => bus.send(text("to")?, text("kind")?, text("body")?, number("reply_to")),
        Some("read_messages") => bus.read(number("thread")),
        _ => anyhow::bail!("there's no such tool"),
    }
}

pub fn serve(path: &Path, key: &str, input: impl BufRead, mut output: impl Write) -> Result<()> {
    let mut bus = Bus::by_key(path, key)?;
    for line in input.lines() {
        let Ok(m) = serde_json::from_str::<Value>(&line?) else { continue };
        let Some(id) = m.get("id") else { continue };
        let result = match m["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion": m["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}}, "instructions": ABOUT,
                "serverInfo": {"name": "acpx", "version": env!("CARGO_PKG_VERSION")}}),
            Some("ping") => json!({}),
            Some("tools/list") => json!({"tools": tools()}),
            Some("tools/call") => {
                let (text, failed) = match call(&mut bus, &m["params"]) {
                    Ok(text) => (text, false),
                    Err(e) => (format!("Not done: {e}."), true),
                };
                json!({"content": [{"type": "text", "text": text}], "isError": failed})
            }
            _ => {
                writeln!(
                    output,
                    "{}",
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unknown method"}})
                )?;
                output.flush()?;
                continue;
            }
        };
        writeln!(output, "{}", json!({"jsonrpc": "2.0", "id": id, "result": result}))?;
        output.flush()?;
    }
    Ok(())
}
