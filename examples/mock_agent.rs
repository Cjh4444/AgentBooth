//! A scripted ACP agent for tests. It speaks raw JSON so it can misbehave.
//! The first word of a prompt picks what it does. With the argument `steering`, it takes
//! messages while it works, and their first word picks how it answers.

use std::{
    io::{BufRead, Write, stdin, stdout},
    process::{Command, Stdio},
};

use serde_json::{Value, json};

fn send(v: Value) {
    let mut out = stdout().lock();
    writeln!(out, "{v}").and_then(|()| out.flush()).expect("client closed the pipe");
}

/// Real agents never reuse a session id, so neither does this one.
fn session() -> String {
    format!("mock-{}", std::process::id())
}

fn update(u: Value) {
    send(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session(), "update": u}}));
}

fn say(text: &str) {
    update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}));
}

/// Call one tool on the server booth passed in, as a real agent would.
fn call_tool(server: &Value, name: &str, arguments: Value) -> String {
    let args = server["args"].as_array().into_iter().flatten().filter_map(Value::as_str);
    let mut child = Command::new(server["command"].as_str().expect("no tools were passed in"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("tool process");
    let call =
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
    writeln!(child.stdin.take().expect("stdin"), "{call}").expect("write");
    let out = child.wait_with_output().expect("output").stdout;
    let reply: Value = serde_json::from_slice(&out).expect("json");
    reply["result"]["content"][0]["text"].as_str().unwrap_or("no text").to_owned()
}

fn mode(current: &str) -> Value {
    json!([{"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": current, "options": [
        {"value": "default", "name": "Default"}, {"value": "plan", "name": "Plan"},
        {"value": "auto", "name": "Auto"}, {"value": "bypassPermissions", "name": "Bypass"}]}])
}

fn main() {
    // The prompt waiting for an answer or a cancel.
    let mut turn: Option<Value> = None;
    let mut server = Value::Null;
    let end = |turn: &mut Option<Value>, reason: &str| {
        if let Some(id) = turn.take() {
            send(json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": reason}}));
        }
    };
    for line in stdin().lock().lines() {
        let m: Value = serde_json::from_str(&line.expect("stdin")).expect("json");
        let reply = |r: Value| send(json!({"jsonrpc": "2.0", "id": m["id"], "result": r}));
        match m["method"].as_str() {
            Some("initialize") => reply(json!({"protocolVersion": 1,
                "_meta": {"steering": {"supported": std::env::args().any(|a| a == "steering")}},
                "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true}}})),
            Some("session/new") => {
                server = m["params"]["mcpServers"][0].clone();
                reply(json!({"sessionId": session(), "configOptions": mode("default")}));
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
            Some("_session/steering") => {
                let p = &m["params"];
                assert_eq!(p["sessionId"], session());
                assert_eq!(p["_meta"]["steering"]["idleBehavior"], "promptRequired");
                let text = p["prompt"][0]["text"].as_str().unwrap_or("");
                let refuse = |code: i32| {
                    let error = json!({"code": code, "message": "no\u{1b}]0;OWNED\u{7} thanks"});
                    send(json!({"jsonrpc": "2.0", "id": m["id"], "error": error}));
                };
                match text.split_whitespace().next().unwrap_or("") {
                    // The turn ends just before the message comes, and the client hears that first or last.
                    "early" => {
                        end(&mut turn, "end_turn");
                        reply(json!({"outcome": "promptRequired"}));
                    }
                    "late" => {
                        reply(json!({"outcome": "promptRequired"}));
                        end(&mut turn, "end_turn");
                    }
                    "refuse" => refuse(-32602),
                    "fail" => refuse(-32603),
                    "odd" => reply(json!({"outcome": "odd\u{1b}]0;OWNED\u{7} words"})),
                    "ignore" => {}
                    "die" => std::process::exit(3),
                    _ => {
                        reply(json!({"outcome": "injected"}));
                        say(&format!("read: {text}, blocks: {}\n\n", p["prompt"].as_array().map_or(0, Vec::len)));
                        if text == "finish" {
                            end(&mut turn, "end_turn");
                        }
                    }
                }
            }
            Some("session/prompt") => {
                turn = Some(m["id"].clone());
                let text = m["params"]["prompt"][0]["text"].as_str().unwrap_or("");
                match text.split_whitespace().next().unwrap_or("") {
                    "tell" => {
                        let mut words = text.splitn(3, ' ').skip(1);
                        let (to, body) = (words.next(), words.next());
                        say(&call_tool(&server, "send_message", json!({"to": to, "kind": "task", "body": body})));
                        end(&mut turn, "end_turn");
                    }
                    // How booth says there is mail.
                    "New" => {
                        say(&call_tool(&server, "read_messages", json!({})));
                        end(&mut turn, "end_turn");
                    }
                    "usage" => {
                        update(json!({"sessionUpdate": "usage_update", "used": 50, "size": 100, "_meta": {
                            "_claude/rateLimit": {"status": "allowed", "rateLimitType": "five_hour", "utilization": 0.4}}}));
                        let usage = json!({"totalTokens": 2500, "inputTokens": 2000, "outputTokens": 500});
                        send(
                            json!({"jsonrpc": "2.0", "id": turn.take(), "result": {"stopReason": "end_turn", "usage": usage}}),
                        );
                    }
                    // Shows what the prompt was made of.
                    "blocks" => {
                        let blocks = m["params"]["prompt"].as_array().into_iter().flatten();
                        let kinds: Vec<&str> = blocks.clone().filter_map(|b| b["type"].as_str()).collect();
                        let texts: Vec<&str> = blocks.filter_map(|b| b["text"].as_str()).collect();
                        say(&format!("got {}: {}", kinds.join(" "), texts.join(" + ")));
                        end(&mut turn, "end_turn");
                    }
                    // booth's handoff request, answered as claude-agent-acp does at a usage limit.
                    "Write" => {
                        say("You've hit your limit");
                        let data = json!({"errorKind": "rate_limit", "rateLimit": {"status": "rejected"}});
                        let error = json!({"code": -32003, "message": "Quota exceeded", "data": data});
                        send(json!({"jsonrpc": "2.0", "id": turn.take(), "error": error}));
                    }
                    "hang" => say("working on it"),
                    "crash" => std::process::exit(3),
                    "ask" => {
                        send(json!({"jsonrpc": "2.0", "id": "perm", "method": "session/request_permission", "params": {
                        "sessionId": session(),
                        "toolCall": {"toolCallId": "t1", "title": "Run a command", "kind": "execute",
                            "rawInput": {"command": "rm -rf ./build", "timeout": 5}},
                        "options": [{"optionId": "yes", "name": "Yes", "kind": "allow_once"},
                            {"optionId": "no", "name": "No", "kind": "reject_once"}]}}))
                    }
                    "plan" => {
                        send(json!({"jsonrpc": "2.0", "id": "perm", "method": "session/request_permission", "params": {
                        "sessionId": session(),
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
