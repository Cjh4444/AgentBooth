//! A scripted ACP agent for tests. It speaks raw JSON so it can misbehave.
//! The first word of a prompt picks what it does. With the argument `steering`, it takes
//! messages while it works, and their first word picks how it answers. `models=a,b` and
//! `modes=a,b` set what it offers; it starts in the first of each and refuses the model `broken`.
//! With `stubborn` it refuses to change models, and with `signed-out` it starts no session.

use std::{
    io::{BufRead, Write, stdin, stdout},
    process::{Command, Stdio},
    sync::OnceLock,
};

use serde_json::{Value, json};

fn send(v: Value) {
    let mut out = stdout().lock();
    writeln!(out, "{v}").and_then(|()| out.flush()).expect("client closed the pipe");
}

/// The session that was loaded, if one was.
static LOADED: OnceLock<String> = OnceLock::new();

/// Real agents never reuse a session id, so neither does this one.
fn session() -> String {
    LOADED.get().cloned().unwrap_or_else(|| format!("mock-{}", std::process::id()))
}

fn update(u: Value) {
    update_in(&session(), u);
}

fn update_in(session: &str, u: Value) {
    send(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session, "update": u}}));
}

/// A subagent's session id.
fn kid(name: &str) -> String {
    format!("{}-{name}", session())
}

/// Say how a subagent is doing, as claude-agent-acp does: in its parent's session.
fn kid_state(name: &str, state: Value) {
    update(json!({"sessionUpdate": "subagent_update", "sessionId": kid(name), "state": state}));
}

/// Start two subagents whose updates interleave. No `tool_call` tells the parent.
fn start_kids() {
    for name in ["api-fix", "tests"] {
        update(json!({"sessionUpdate": "subagent_update", "sessionId": kid(name), "title": name,
            "description": "general-purpose", "capabilities": {"cancel": {}}, "state": {"state": "running"}}));
        let told = json!({"sessionUpdate": "session_message", "messageId": format!("call-{name}"),
            "senderSessionId": session(), "recipientSessionId": kid(name),
            "content": [{"type": "text", "text": format!("please do {name}")}]});
        update(told.clone());
        update_in(&kid(name), told);
        update_in(
            &kid(name),
            json!({"sessionUpdate": "config_option_update", "configOptions": settings(&["plan".into(), String::new()])}),
        );
    }
    for step in 0..2 {
        for name in ["api-fix", "tests"] {
            // Both use the same call ids, which only their sessions tell apart.
            update_in(
                &kid(name),
                json!({"sessionUpdate": "tool_call", "toolCallId": format!("t{step}"),
                    "title": format!("{name} step {step}"), "status": "in_progress"}),
            );
        }
    }
    update_in(&kid("nobody"), json!({"sessionUpdate": "tool_call", "toolCallId": "t0", "title": "stray step"}));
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

/// The choices given as an argument, such as `models=a,b`.
fn offered(kind: &str) -> Vec<String> {
    let given = std::env::args().find_map(|a| Some(a.strip_prefix(kind)?.strip_prefix("s=")?.to_owned()));
    let given = given.or_else(|| (kind == "mode").then(|| "default,plan,auto,bypassPermissions".into()));
    given.iter().flat_map(|g| g.split(',')).map(Into::into).collect()
}

/// The current mode and model. Like real agents, it leaves out a setting it has no choices for.
fn settings(current: &[String; 2]) -> Value {
    let one = |kind: &str, current: &String| {
        let name = |v: &str| v[..1].to_uppercase() + &v[1..];
        let choices: Vec<Value> = offered(kind).iter().map(|v| json!({"value": v, "name": name(v)})).collect();
        (!choices.is_empty()).then(|| {
            json!({"id": kind, "name": name(kind), "category": kind, "type": "select", "currentValue": current,
                "options": choices})
        })
    };
    [one("mode", &current[0]), one("model", &current[1])].into_iter().flatten().collect()
}

fn has(arg: &str) -> bool {
    std::env::args().any(|a| a == arg)
}

fn main() {
    // The prompt waiting for an answer or a cancel.
    let mut turn: Option<Value> = None;
    let mut server = Value::Null;
    let mut current = ["mode", "model"].map(|kind| offered(kind).into_iter().next().unwrap_or_default());
    // Whether the client knows subagents, and whether the turn waits for them.
    let (mut kids_ok, mut waits) = (false, false);
    let end = |turn: &mut Option<Value>, reason: &str| {
        if let Some(id) = turn.take() {
            send(json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": reason}}));
        }
    };
    for line in stdin().lock().lines() {
        let m: Value = serde_json::from_str(&line.expect("stdin")).expect("json");
        let reply = |r: Value| send(json!({"jsonrpc": "2.0", "id": m["id"], "result": r}));
        match m["method"].as_str() {
            Some("initialize") => {
                kids_ok = m["params"]["clientCapabilities"]["subagents"].is_object();
                reply(json!({"protocolVersion": 1,
                    "_meta": {"steering": {"supported": has("steering")}},
                    "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true}}}));
            }
            Some("session/new") if has("signed-out") => {
                let error = json!({"code": -32000, "message": "Authentication required for me@example.com"});
                send(json!({"jsonrpc": "2.0", "id": m["id"], "error": error}));
            }
            Some("session/new") => {
                server = m["params"]["mcpServers"][0].clone();
                reply(json!({"sessionId": session(), "configOptions": settings(&current)}));
                update(json!({"sessionUpdate": "available_commands_update",
                    "availableCommands": [{"name": "review", "description": "Review changes"}]}));
            }
            Some("session/load") => {
                _ = LOADED.set(m["params"]["sessionId"].as_str().expect("a session id").to_owned());
                update(
                    json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "old question"}}),
                );
                say("old answer");
                reply(json!({"configOptions": settings(&current)}));
            }
            Some("session/set_config_option") => {
                let is_model = m["params"]["configId"] == "model";
                let value = m["params"]["value"].as_str().unwrap_or("default");
                if value == "broken" || (is_model && has("stubborn")) {
                    let why =
                        if value == "broken" { "that model is down" } else { "not on\u{1b}]0;OWNED\u{7} your plan" };
                    let error = json!({"code": -32602, "message": why});
                    send(json!({"jsonrpc": "2.0", "id": m["id"], "error": error}));
                    continue;
                }
                current[usize::from(is_model)] = value.to_owned();
                reply(json!({"configOptions": settings(&current)}));
            }
            // Stops the turn and the subagents it waits for, or only the subagent it names.
            Some("session/cancel") => {
                let id = m["params"]["sessionId"].as_str().unwrap_or("");
                for name in ["api-fix", "tests"] {
                    if id == kid(name) || (waits && id == session()) {
                        kid_state(name, json!({"state": "idle", "stopReason": "cancelled"}));
                    }
                }
                if id == session() {
                    waits = false;
                    end(&mut turn, "cancelled");
                }
            }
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
                    "which" => {
                        let model = if current[1].is_empty() { "default" } else { &current[1] };
                        say(&format!("this is {model}"));
                        end(&mut turn, "end_turn");
                    }
                    "Switched" if m["params"]["prompt"][1]["text"] == "fail" => {
                        let error = json!({"code": -32603, "message": "overloaded"});
                        send(json!({"jsonrpc": "2.0", "id": turn.take(), "error": error}));
                    }
                    // Shows what the prompt was made of.
                    "blocks" | "Switched" => {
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
                    // Subagents in the background go on after the turn; the others hold it open.
                    "kids" => {
                        assert!(kids_ok, "the client doesn't know subagents");
                        start_kids();
                        waits = text == "kids wait";
                        if !waits {
                            say("they are at it");
                            end(&mut turn, "end_turn");
                        }
                    }
                    "kid-asks" => {
                        kid_state("api-fix", json!({"state": "requires_action"}));
                        send(
                            json!({"jsonrpc": "2.0", "id": "kid-perm", "method": "session/request_permission", "params": {
                        "sessionId": kid("api-fix"),
                        "toolCall": {"toolCallId": "t9", "title": "Remove the build", "kind": "execute",
                            "rawInput": {"command": "rm -rf ./build"}},
                        "options": [{"optionId": "yes", "name": "Yes", "kind": "allow_once"},
                            {"optionId": "no", "name": "No", "kind": "reject_once"}]}}),
                        );
                        end(&mut turn, "end_turn");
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
            None if m["id"] == "kid-perm" => {
                kid_state("api-fix", json!({"state": "running"}));
                let text = format!("fixed after {}", m["result"]["outcome"]["optionId"]);
                update_in(
                    &kid("api-fix"),
                    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}),
                );
                kid_state("api-fix", json!({"state": "idle", "stopReason": "end_turn"}));
            }
            None if m["id"] == "perm" => {
                say(&format!("outcome: {}", m["result"]["outcome"]));
                end(&mut turn, "end_turn");
            }
            _ => {}
        }
    }
}
