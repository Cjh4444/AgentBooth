//! The guide of `booth tour`: a scripted ACP agent that shows the user around. It uses no account
//! and no AI, and reads and changes nothing. Words in a prompt pick what it plays.

use std::{
    collections::VecDeque,
    io::{BufRead, Write, stdin, stdout},
    process::{Command, Stdio},
    sync::mpsc::{Receiver, channel},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

const WELCOME: &str = "# Welcome to booth

I'm your guide. I'm a script, not an AI, and nothing I show you really runs. Everything around me is the real booth, \
in a folder that is deleted when you quit. Type `next` to skip a step.

";

/// What to do at each step, and how to go on after the last.
const STEPS: [&str; 6] = [
    "**1 of 5 · Give an agent work**

Type `fix the failing test` and press enter.
",
    "**2 of 5 · Review a plan**

Type `plan a coupon feature`. The plan opens by itself, and says what to press.
",
    "**3 of 5 · Look into subagents**

Type `use subagents to check the code`. One line shows both of them. Click it, then press enter on one to see its work. \
To come back here, press ctrl+t, esc and enter.
",
    "**4 of 5 · Run a second agent**

Type `:new guide reviewer`. Commands with `:` are booth's own. The new agent takes the screen and tells you how to \
come back to me.
",
    "**5 of 5 · Let agents talk to each other**

Type `ask reviewer to check the fix`.
",
    "**That's the tour**

- `:messages` shows what we said to each other. Enter opens a chat, and esc goes back.
- `:help` lists every key and command.
- `:quit` ends the tour. Then run `booth` in one of your projects to start a real agent.
",
];

const PLAN: &str = "# Add coupons

1. Add a `Coupon` type with a code and a percentage
2. Apply it once, in `total()`
3. Reject codes that have expired

## From your guide

Comment on a plan as you would on a pull request:

- Press the down arrow until you are on step 2
- Press `c`, type `in which order do discounts apply?` and press enter
- Press `s` to send it
";

const REVISED: &str = "# Add coupons

1. Add a `Coupon` type with a code and a percentage
2. Apply it once, in `total()`, **after** the member discount
3. Reject codes that have expired

## From your guide

Step 2 changed after your comment. Press `a` twice to approve the plan, then `1` to let the agent start.
";

struct Guide {
    input: Receiver<Value>,
    /// What came while a turn was playing, for after it.
    later: VecDeque<Value>,
    session: String,
    /// The booth tools for messages, as booth passed them in.
    server: Value,
    /// The step the user is at, in `STEPS`.
    step: usize,
    /// Whether the user stopped this turn.
    stopped: bool,
    /// Numbers tool calls and requests.
    count: usize,
}

fn send(v: Value) {
    let mut out = stdout().lock();
    // booth has closed the agent.
    if writeln!(out, "{v}").and_then(|()| out.flush()).is_err() {
        std::process::exit(0);
    }
}

impl Guide {
    fn update_in(&self, session: &str, update: Value) {
        send(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session, "update": update}}));
    }

    fn update(&self, update: Value) {
        self.update_in(&self.session, update);
    }

    fn next(&mut self) -> Value {
        self.later.pop_front().or_else(|| self.input.recv().ok()).unwrap_or_else(|| std::process::exit(0))
    }

    /// Wait as if working, unless the user stops the turn.
    fn pause(&mut self, ms: u64) {
        let end = Instant::now() + Duration::from_millis(ms);
        while !self.stopped {
            match self.input.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(m) if m["method"] == "session/cancel" => self.stopped = true,
                Ok(m) => self.later.push_back(m),
                Err(_) => return,
            }
        }
    }

    /// Say all of it at once, unlike an agent that is thinking.
    fn show(&self, text: &str) {
        self.update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}));
    }

    fn say(&mut self, text: &str) {
        for word in text.split_inclusive(' ') {
            if self.stopped {
                return;
            }
            self.show(word);
            self.pause(25);
        }
    }

    fn id(&mut self) -> String {
        self.count += 1;
        format!("guide-{}", self.count)
    }

    /// Play a tool call from start to end.
    fn tool(&mut self, title: &str, kind: &str, content: Value) {
        if self.stopped {
            return;
        }
        let id = self.id();
        self.update(json!({"sessionUpdate": "tool_call", "toolCallId": id, "title": title, "kind": kind,
            "status": "in_progress"}));
        self.pause(700);
        let status = if self.stopped { "failed" } else { "completed" };
        self.update(json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status,
            "content": content}));
    }

    /// Ask for approval, and say whether the user gave it.
    fn allowed(&mut self, call: Value, yes: &str, no: &str) -> bool {
        if self.stopped {
            return false;
        }
        let id = self.id();
        send(json!({"jsonrpc": "2.0", "id": id, "method": "session/request_permission", "params": {
            "sessionId": self.session, "toolCall": call,
            "options": [{"optionId": "yes", "name": yes, "kind": "allow_once"},
                {"optionId": "no", "name": no, "kind": "reject_once"}]}}));
        loop {
            let Ok(m) = self.input.recv() else { std::process::exit(0) };
            if m["method"] == "session/cancel" {
                self.stopped = true;
                return false;
            } else if m["method"].is_null() && m["id"] == *id {
                return m["result"]["outcome"]["optionId"] == "yes";
            }
            self.later.push_back(m);
        }
    }

    /// Call one of booth's message tools, as a real agent would.
    fn call(&self, name: &str, arguments: Value) -> Option<String> {
        let args = self.server["args"].as_array()?.iter().filter_map(Value::as_str);
        let mut child = Command::new(self.server["command"].as_str()?)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}});
        writeln!(child.stdin.take()?, "{call}").ok()?;
        let reply: Value = serde_json::from_slice(&child.wait_with_output().ok()?.stdout).ok()?;
        Some(reply["result"]["content"][0]["text"].as_str()?.to_owned())
    }

    /// The same, shown as a tool call.
    fn message_tool(&mut self, name: &str, arguments: Value) -> String {
        let answer = self.call(name, arguments).unwrap_or_default();
        self.tool(&format!("booth: {name}"), "other", json!([]));
        answer
    }

    /// What the user should do now.
    fn now(&self) -> String {
        let who = self.call("list_agents", json!({})).unwrap_or_default();
        let name = who.strip_prefix("You are ").and_then(|w| w.split(".\n").next()).unwrap_or("guide");
        if name == "guide" {
            return STEPS[self.step].into();
        }
        // The second agent, which the user was asked to start.
        format!(
            "I'm **{name}**, a second agent in this window. guide is still there, behind me. booth tells you when an \
             agent you can't see needs you.\n\nPress ctrl+t to see us both, ← to move to guide, and enter to open it. \
             Then type `ask reviewer to check the fix`.\n"
        )
    }

    /// Go to a step of the tour, unless the user stopped this turn.
    fn go_to(&mut self, step: usize) {
        if !self.stopped {
            self.step = step;
            let now = self.now();
            self.show(&format!("\n\n---\n\n{now}"));
        }
    }

    /// Say hello before the user has sent anything.
    fn greet(&mut self) {
        // booth first has to take in that the session is open.
        self.pause(300);
        let now = self.now();
        let text = if now == STEPS[0] { format!("{WELCOME}{now}") } else { now };
        self.show(&text);
    }

    fn fix(&mut self) {
        self.say("I'll run the tests first, then look at the cart.\n\n");
        let failed = "member_discount ... FAILED\nleft: 81, right: 90";
        self.tool("cargo test", "execute", json!([{"type": "content", "content": {"type": "text", "text": failed}}]));
        self.tool("Read src/cart.rs", "read", json!([]));
        self.say("The discount is taken off **twice**: once per item and again on the sum. I'll keep the second.\n\n");
        self.tool(
            "Edit src/cart.rs",
            "edit",
            json!([{"type": "diff", "path": "src/cart.rs",
                "oldText": "    let sum: u32 = prices.iter().map(|p| discounted(*p)).sum();\n    discounted(sum)\n",
                "newText": "    let sum: u32 = prices.iter().sum();\n    discounted(sum)\n"}]),
        );
        self.say("**From your guide:** when an agent asks for approval, booth shows what it would run. Press `1` to allow it.\n\n");
        let call = json!({"toolCallId": self.id(), "title": "Run the tests", "kind": "execute",
            "rawInput": {"command": "cargo test"}});
        if self.allowed(call, "Yes", "No") {
            self.pause(600);
            self.say("All 3 tests pass. To commit it:\n\n```sh\ngit commit -am \"Take the member discount off once\"\n```\n\n");
            self.say("**From your guide:** click `[ Copy ]` or press ctrl+y to copy that. Click `cargo test` above to see its output.\n");
        } else {
            self.say("I won't run them. The change is ready for you to look at.\n");
        }
        self.go_to(1);
    }

    fn plan(&mut self, revised: bool) {
        self.say(if revised { "Here is the plan again.\n\n" } else { "Here is what I'd do.\n\n" });
        let plan = if revised { REVISED } else { PLAN };
        let call = json!({"toolCallId": self.id(), "title": "Approve Plan", "kind": "switch_mode",
            "rawInput": {"plan": plan}});
        // If not, the user's comments come as the next prompt.
        if self.allowed(call, "Yes", "Keep planning") {
            self.say("Approved. A real agent would start on step 1 now.\n");
            self.go_to(2);
        }
    }

    fn subagents(&mut self) {
        self.say("Two subagents can look at this at the same time.\n\n");
        let kids = [("bugs", "Look for bugs in the cart"), ("tests", "Look for missing tests")]
            .map(|(name, task)| (format!("{}-{name}", self.id()), name, task));
        for (id, name, task) in &kids {
            self.update(json!({"sessionUpdate": "subagent_update", "sessionId": id, "title": name,
                "description": "explorer", "state": {"state": "running"}}));
            let told = json!({"sessionUpdate": "session_message", "messageId": format!("{id}-task"),
                "senderSessionId": self.session, "recipientSessionId": id,
                "content": [{"type": "text", "text": task}]});
            self.update(told.clone());
            self.update_in(id, told);
        }
        for step in ["Read src/cart.rs", "Search for discounted(", "Read Cargo.toml"] {
            for (id, ..) in &kids {
                self.update_in(
                    id,
                    json!({"sessionUpdate": "tool_call", "toolCallId": step, "title": step,
                    "kind": "read", "status": "completed"}),
                );
            }
            self.pause(2000);
        }
        let reason = if self.stopped { "cancelled" } else { "end_turn" };
        for (id, name, _) in &kids {
            let found = if *name == "bugs" { "No other bugs found." } else { "An empty cart has no test." };
            if !self.stopped {
                self.update_in(
                    id,
                    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": found}}),
                );
            }
            self.update(json!({"sessionUpdate": "subagent_update", "sessionId": id,
                "state": {"state": "idle", "stopReason": reason}}));
        }
        self.say(
            "Both are done: no other bugs, but **an empty cart has no test**. You can still click their line above.\n",
        );
        self.go_to(3);
    }

    fn ask_reviewer(&mut self) {
        let body = "Please check my fix in `src/cart.rs`: the member discount is now taken off once, on the sum.";
        let sent = self.message_tool("send_message", json!({"to": "reviewer", "kind": "task", "body": body}));
        if sent.starts_with("Sent #") {
            self.say("I've asked reviewer. The answer will wake me.\n");
        } else {
            self.say("There is no agent called reviewer yet.\n");
            self.go_to(3);
        }
    }

    /// Read new messages, and answer the ones that ask for something.
    fn mail(&mut self) {
        let mail = self.message_tool("read_messages", json!({}));
        for message in mail.split("--- #").skip(1) {
            // As in "7 from guide to reviewer · task · thread 7", then the text.
            let (head, body) = message.split_once('\n').unwrap_or((message, ""));
            let Some((id, rest)) = head.split_once(" from ") else { continue };
            let from = rest.split(' ').next().unwrap_or_default();
            if head.contains("· task ·") {
                self.say(&format!("{from} wants a fix checked.\n\n"));
                self.tool("Read src/cart.rs", "read", json!([]));
                let answer = "Looks right. One gap: an empty cart has no test.";
                self.message_tool(
                    "send_message",
                    json!({"to": from, "kind": "reply", "reply_to": id.parse::<i64>().ok(), "body": answer}),
                );
                self.say(&format!("I've told {from} it looks right, with one gap in the tests.\n"));
            } else {
                self.say(&format!("{from} answered: {}\n", body.trim()));
                self.go_to(5);
            }
        }
    }

    fn turn(&mut self, prompt: &str) {
        let has = |word: &str| prompt.to_lowercase().contains(word);
        if prompt.starts_with("New booth message") {
            self.mail();
        } else if has("plan") {
            self.plan(has("update the plan"));
        } else if has("reviewer") {
            self.ask_reviewer();
        } else if has("subagent") {
            self.subagents();
        } else if has("fix") || has("test") {
            self.fix();
        } else {
            let skip = usize::from(prompt.trim().eq_ignore_ascii_case("next"));
            self.go_to((self.step + skip).min(STEPS.len() - 1));
        }
    }
}

/// Speak ACP on stdin and stdout until booth closes them.
pub fn run() {
    let (tx, input) = channel();
    std::thread::spawn(move || {
        let messages = stdin().lock().lines().map_while(Result::ok).filter_map(|l| serde_json::from_str(&l).ok());
        for m in messages {
            if tx.send(m).is_err() {
                return;
            }
        }
    });
    let session = format!("guide-{}", std::process::id());
    let mut guide =
        Guide { input, later: VecDeque::new(), session, server: Value::Null, step: 0, stopped: false, count: 0 };
    loop {
        let m = guide.next();
        let reply = |r: Value| send(json!({"jsonrpc": "2.0", "id": m["id"], "result": r}));
        match m["method"].as_str() {
            Some("initialize") => {
                reply(json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true}}));
            }
            // It keeps no conversations, so an earlier one starts the tour again.
            Some(method @ ("session/new" | "session/load")) => {
                guide.server = m["params"]["mcpServers"][0].clone();
                if method == "session/load" {
                    guide.session = m["params"]["sessionId"].as_str().unwrap_or_default().to_owned();
                    reply(json!({}));
                } else {
                    reply(json!({"sessionId": guide.session}));
                }
                guide.greet();
            }
            Some("session/prompt") => {
                guide.stopped = false;
                let blocks = m["params"]["prompt"].as_array().into_iter().flatten();
                let text: Vec<&str> = blocks.filter_map(|b| b["text"].as_str()).collect();
                guide.turn(&text.join("\n"));
                let reason = if guide.stopped { "cancelled" } else { "end_turn" };
                reply(json!({"stopReason": reason}));
            }
            Some(method) if !m["id"].is_null() => {
                let error = json!({"code": -32601, "message": format!("the guide has no {method}")});
                send(json!({"jsonrpc": "2.0", "id": m["id"], "error": error}));
            }
            _ => {}
        }
    }
}
