//! A scripted ACP agent for tests. It speaks raw JSON so it can misbehave.
//! The first word of a prompt picks what it does.

use std::io::{BufRead, Write, stdin, stdout};

use serde_json::{Value, json};

fn send(v: Value) {
    let mut out = stdout().lock();
    writeln!(out, "{v}").and_then(|()| out.flush()).expect("client closed the pipe");
}

fn update(u: Value) {
    send(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "mock-1", "update": u}}));
}

fn say(text: &str) {
    update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}));
}

fn mode(current: &str) -> Value {
    json!([{"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": current, "options": [
        {"value": "default", "name": "Default"}, {"value": "plan", "name": "Plan"},
        {"value": "auto", "name": "Auto"}, {"value": "bypassPermissions", "name": "Bypass"}]}])
}

fn main() {
    // The prompt waiting for an answer or a cancel.
    let mut turn: Option<Value> = None;
    let end = |turn: &mut Option<Value>, reason: &str| {
        if let Some(id) = turn.take() {
            send(json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": reason}}));
        }
    };
    for line in stdin().lock().lines() {
        let m: Value = serde_json::from_str(&line.expect("stdin")).expect("json");
        let reply = |r: Value| send(json!({"jsonrpc": "2.0", "id": m["id"], "result": r}));
        match m["method"].as_str() {
            Some("initialize") => reply(json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true}})),
            Some("session/new") => {
                reply(json!({"sessionId": "mock-1", "configOptions": mode("default")}));
                update(json!({"sessionUpdate": "available_commands_update",
                    "availableCommands": [{"name": "review", "description": "Review changes"}]}));
            }
            Some("session/load") => {
                update(
                    json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "old question"}}),
                );
                say("old answer");
                reply(json!({"configOptions": mode("default")}));
            }
            Some("session/set_config_option") => {
                reply(json!({"configOptions": mode(m["params"]["value"].as_str().unwrap_or("default"))}));
            }
            Some("session/cancel") => end(&mut turn, "cancelled"),
            Some("session/prompt") => {
                turn = Some(m["id"].clone());
                let text = m["params"]["prompt"][0]["text"].as_str().unwrap_or("");
                match text.split_whitespace().next().unwrap_or("") {
                    "hang" => say("working on it"),
                    "crash" => std::process::exit(3),
                    "ask" => {
                        send(json!({"jsonrpc": "2.0", "id": "perm", "method": "session/request_permission", "params": {
                        "sessionId": "mock-1",
                        "toolCall": {"toolCallId": "t1", "title": "Run a command", "kind": "execute",
                            "rawInput": {"command": "rm -rf ./build", "timeout": 5}},
                        "options": [{"optionId": "yes", "name": "Yes", "kind": "allow_once"},
                            {"optionId": "no", "name": "No", "kind": "reject_once"}]}}))
                    }
                    "plan" => {
                        send(json!({"jsonrpc": "2.0", "id": "perm", "method": "session/request_permission", "params": {
                        "sessionId": "mock-1",
                        "toolCall": {"toolCallId": "t2", "title": "Approve Plan", "kind": "switch_mode",
                            "rawInput": {"plan": "# Plan\n1. first step"}},
                        "options": [{"optionId": "go", "name": "Yes", "kind": "allow_once"},
                            {"optionId": "keep", "name": "Keep planning", "kind": "reject_once"}]}}))
                    }
                    "hostile" => {
                        say(
                            "\u{1b}]0;OWNED\u{7}\u{1b}[2J\u{1b}[31mstill here\u{1b}]52;c;b3duZWQ=\u{7}\n\n```sh\necho \u{1b}[8mhidden\n```\n",
                        );
                        end(&mut turn, "end_turn");
                    }
                    _ => {
                        say("Run **this**:\n\n```sh\necho ");
                        say(&"x".repeat(120));
                        say(" done\n```\n");
                        end(&mut turn, "end_turn");
                    }
                }
            }
            None if m["id"] == "perm" => {
                say(&format!("outcome: {}", m["result"]["outcome"]));
                end(&mut turn, "end_turn");
            }
            _ => {}
        }
    }
}
