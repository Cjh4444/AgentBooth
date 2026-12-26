use std::{cell::RefCell, rc::Rc, time::Duration};

use ratatui::{Terminal, backend::TestBackend};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use super::*;
use crate::agents::{Agents, Losing, Tagged};

#[path = "app/switch_tests.rs"]
mod switch;

struct Rig {
    app: App,
    sent: UnboundedReceiver<ToAgent>,
    copied: Rc<RefCell<Vec<String>>>,
    screen: Terminal<TestBackend>,
}

impl Rig {
    fn new(width: u16, height: u16) -> Self {
        let (tx, sent) = unbounded_channel();
        let copied = Rc::new(RefCell::new(Vec::new()));
        let sink = copied.clone();
        let clipboard = Box::new(move |t: &str| {
            sink.borrow_mut().push(t.to_owned());
            Ok(())
        });
        let mut app = App::new("mock".into(), "/".into(), None, tx, clipboard);
        app.agent_event(FromAgent::Ready { session: "s1".into(), options: Vec::new() });
        app.clock = || Some(("2026-03-01".into(), "9:05am".into()));
        Self { app, sent, copied, screen: Terminal::new(TestBackend::new(width, height)).unwrap() }
    }
    fn draw(&mut self) -> Vec<String> {
        self.screen.draw(|f| self.app.draw(f)).unwrap();
        let b = self.screen.backend().buffer();
        (0..b.area.height).map(|y| (0..b.area.width).map(|x| b[(x, y)].symbol()).collect()).collect()
    }
    fn say(&mut self, text: &str) {
        let u = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}});
        self.app.agent_event(FromAgent::Update(Box::new(serde_json::from_value(u).unwrap())));
    }
    fn press(&mut self, code: KeyCode) {
        self.app.input(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }
    fn kind(&mut self, text: &str) {
        text.chars().for_each(|c| self.press(KeyCode::Char(c)));
    }
    fn mouse(&mut self, kind: MouseEventKind, column: u16, row: u16) {
        self.app.input(Event::Mouse(MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }));
    }
    /// Click the first place `text` appears.
    fn click(&mut self, text: &str) {
        let (x, y) = find(&self.draw(), text);
        self.mouse(MouseEventKind::Down(MouseButton::Left), x, y);
        self.mouse(MouseEventKind::Up(MouseButton::Left), x, y);
    }
    fn ask(&mut self, command: &str) -> std::sync::mpsc::Receiver<Option<String>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let r: RequestPermissionRequest = serde_json::from_value(json!({"sessionId": "s1",
            "toolCall": {"toolCallId": "t", "title": "Run it", "rawInput": {"command": command, "cwd": "/tmp"}},
            "options": [{"optionId": "y", "name": "Yes", "kind": "allow_once"}, {"optionId": "n", "name": "No", "kind": "reject_once"}]}))
        .unwrap();
        self.app.agent_event(FromAgent::Permission(Box::new(r), Box::new(move |o| tx.send(o).unwrap())));
        rx
    }
    /// The blocks of the prompt just sent, as JSON.
    fn blocks(&mut self) -> Value {
        let Ok(ToAgent::Prompt(blocks)) = self.sent.try_recv() else { panic!("nothing sent") };
        serde_json::to_value(blocks).unwrap()
    }
    fn prompted(&mut self) -> String {
        self.blocks()[0]["text"].as_str().unwrap().to_owned()
    }
    fn ctrl(&mut self, c: char) {
        self.app.input(Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)));
    }
    fn image(&mut self, data: &str) {
        self.app.agent_event(FromAgent::Images(true));
        self.app.agent_event(FromAgent::Found(Found::Image(Ok((data.into(), None)))));
    }
}

/// What a window does for all its agents, for a window with only this one.
impl App {
    fn tick(&mut self) {
        tick(&mut [self]);
    }
    fn while_away<T>(&mut self, work: impl FnOnce() -> T) -> T {
        while_away([self].into_iter(), work)
    }
}

fn find(screen: &[String], text: &str) -> (u16, u16) {
    let hit =
        screen.iter().enumerate().find_map(|(y, l)| l.find(text).map(|i| (l[..i].chars().count() as u16, y as u16)));
    hit.unwrap_or_else(|| panic!("no {text:?} in\n{}", screen.join("\n")))
}

#[test]
fn clicking_copy_in_a_narrow_window_copies_the_source() {
    let mut r = Rig::new(40, 24);
    let command = format!("curl -H 'a: {}' |\n\tsh", "z".repeat(100));
    r.say(&format!("Try:\n\n```sh\n{command}\n```"));
    r.click("[ Copy ]");
    assert_eq!(*r.copied.borrow(), [command]);
    assert!(r.draw().last().unwrap().contains("Copied"));
}

#[test]
fn copy_still_works_after_scrolling_back() {
    let mut r = Rig::new(60, 16);
    r.say("```\nfirst\n```\n");
    r.say(&"filler line\n\n".repeat(60));
    assert!(!r.draw().join("").contains("first"));
    for _ in 0..80 {
        r.mouse(MouseEventKind::ScrollUp, 5, 3);
    }
    r.click("[ Copy ]");
    assert_eq!(*r.copied.borrow(), ["first"]);
    r.click("↓ newest");
    assert!(!r.draw().join("").contains("first"));
}

#[test]
fn dragging_copies_text_without_wraps_or_borders() {
    let mut r = Rig::new(40, 20);
    let long = "w".repeat(70);
    r.say(&format!("```\n{long}\nlast\n```"));
    let screen = r.draw();
    let (x, y) = find(&screen, "www");
    let (_, end) = find(&screen, "last");
    r.mouse(MouseEventKind::Down(MouseButton::Left), x, y);
    r.mouse(MouseEventKind::Drag(MouseButton::Left), 38, end);
    r.mouse(MouseEventKind::Up(MouseButton::Left), 38, end);
    assert_eq!(*r.copied.borrow(), [format!("{long}\nlast")]);
}

#[test]
fn the_mouse_selects_copies_and_scrolls_in_the_prompt() {
    let mut r = Rig::new(40, 24);
    r.say("an answer");
    let long = "word ".repeat(12) + "end";
    r.app.input(Event::Paste(long.clone()));
    let screen = r.draw();
    let ((x, y), (to, end)) = (find(&screen, "word"), find(&screen, "end"));
    assert!(end > y, "it wraps");
    r.mouse(MouseEventKind::Down(MouseButton::Left), x, y);
    r.mouse(MouseEventKind::Drag(MouseButton::Left), to + 2, end);
    r.mouse(MouseEventKind::Up(MouseButton::Left), to + 2, end);
    assert_eq!(*r.copied.borrow(), [long]);
    assert!(r.draw().last().unwrap().contains("Copied"));
    assert!(r.screen.backend().buffer()[(x, y)].modifier.contains(Modifier::REVERSED));
    r.kind("new");
    assert_eq!(r.app.composer.text, "new");
    r.click("ew");
    r.kind("-");
    assert_eq!((r.app.composer.text.as_str(), r.copied.borrow().len()), ("n-ew", 1));
    // Selecting in the conversation lets go of the prompt.
    r.app.input(Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)));
    r.click("an answer");
    r.kind("+");
    assert_eq!(r.app.composer.text, "n+-ew");

    r.app.composer.set((0..30).map(|n| format!("line {n}\n")).collect());
    let (x, y) = find(&r.draw(), "line 29");
    (0..20).for_each(|_| r.mouse(MouseEventKind::ScrollUp, x, y));
    assert!(r.draw().join("").contains("line 0 "));
    r.kind("!");
    assert!(r.draw().join("").contains("line 29"), "typing shows the cursor again");
}

#[test]
fn the_mouse_in_the_prompt_never_answers_what_is_asked() {
    let everywhere = |r: &mut Rig, text: &str| {
        let (_, y) = find(&r.draw(), text);
        // Past the wait that ignores what was meant for something else.
        std::thread::sleep(Duration::from_millis(550));
        for (x, y) in (y - 1..=y + 1).flat_map(|y| (0..80).map(move |x| (x, y))) {
            r.mouse(MouseEventKind::Down(MouseButton::Left), x, y);
            r.mouse(MouseEventKind::Drag(MouseButton::Left), 79 - x, y);
            r.mouse(MouseEventKind::Up(MouseButton::Left), 79 - x, y);
        }
    };
    let mut r = Rig::new(80, 24);
    r.kind("1 unsent");
    let answer = r.ask("rm -rf build");
    everywhere(&mut r, "1 unsent");
    assert!(answer.try_recv().is_err() && r.app.panels.len() == 1);
    assert!(r.copied.borrow().is_empty(), "keys go to the approval, so the prompt doesn't take the mouse either");
    r.app.cancel_panels();

    let answer = r.ask_plan("# Plan");
    std::thread::sleep(Duration::from_millis(550));
    r.press(KeyCode::Esc);
    everywhere(&mut r, "1 unsent");
    assert!(answer.try_recv().is_err() && r.app.panels.len() == 1);
    r.app.cancel_panels();

    let (tx, answer) = std::sync::mpsc::channel();
    let schema = json!({"properties": {"q": {"type": "string", "title": "Which?", "enum": ["red", "blue"]}}});
    let reply = Box::new(move |a| tx.send(a).unwrap());
    r.app.agent_event(FromAgent::Question { message: "Which?".into(), schema, reply });
    r.kind("mine");
    everywhere(&mut r, "mine");
    assert!(answer.try_recv().is_err() && r.app.panels.len() == 1);
    assert!(r.copied.borrow().contains(&"mine".into()), "an answer can be selected");
    assert_eq!(r.app.draft.as_deref(), Some("1 unsent"));
}

#[test]
fn keys_typed_as_an_approval_appears_do_not_answer_it() {
    let mut r = Rig::new(80, 24);
    let answer = r.ask("rm -rf build");
    r.kind("1");
    r.press(KeyCode::Enter);
    assert!(answer.try_recv().is_err());
    let screen = r.draw().join("\n");
    assert!(screen.contains("rm -rf build") && screen.contains("/tmp"), "{screen}");
    std::thread::sleep(Duration::from_millis(550));
    r.press(KeyCode::Enter);
    assert!(answer.try_recv().is_err(), "enter must not pick a default");
    r.press(KeyCode::Char('1'));
    assert_eq!(answer.try_recv().unwrap().as_deref(), Some("y"));
}

#[test]
fn approvals_can_be_clicked_refused_and_cancelled() {
    let mut r = Rig::new(80, 24);
    let answer = r.ask("a");
    r.click("2. No");
    assert!(answer.try_recv().is_err(), "the click was meant for what was there before");
    std::thread::sleep(Duration::from_millis(550));
    r.click("2. No");
    assert_eq!(answer.try_recv().unwrap().as_deref(), Some("n"));
    let answer = r.ask("b");
    std::thread::sleep(Duration::from_millis(550));
    r.press(KeyCode::Esc);
    assert_eq!(answer.try_recv().unwrap().as_deref(), Some("n"));
    let answer = r.ask("c");
    r.app.cancel_panels();
    assert_eq!(answer.try_recv().unwrap(), None);
}

#[test]
fn a_long_command_never_pushes_the_options_away() {
    let mut r = Rig::new(60, 24);
    let _answer = r.ask(&(0..100).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n"));
    let screen = r.draw().join("\n");
    assert!(screen.contains("lines below") && screen.contains("1. Yes") && screen.contains("2. No"), "{screen}");
}

impl Rig {
    fn ask_plan(&mut self, plan: &str) -> std::sync::mpsc::Receiver<Option<String>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let r: RequestPermissionRequest = serde_json::from_value(json!({"sessionId": "s1",
            "toolCall": {"toolCallId": "p", "title": "Approve Plan", "kind": "switch_mode", "rawInput": {"plan": plan}},
            "options": [{"optionId": "auto", "name": "Yes, auto", "kind": "allow_always"},
                {"optionId": "ask", "name": "Yes, ask", "kind": "allow_once"},
                {"optionId": "keep", "name": "Keep planning", "kind": "reject_once"}]}))
        .unwrap();
        self.app.agent_event(FromAgent::Permission(Box::new(r), Box::new(move |o| tx.send(o).unwrap())));
        rx
    }
    fn working(&mut self) {
        self.kind("plan it");
        self.press(KeyCode::Enter);
        assert!(matches!(self.sent.try_recv(), Ok(ToAgent::Prompt(_))));
    }
}

#[test]
fn a_plan_opens_for_comments_which_refuse_it_and_follow_as_one_prompt() {
    let mut r = Rig::new(80, 24);
    r.working();
    let answer = r.ask_plan("# Plan\n1. delete everything\n2. rest");
    std::thread::sleep(Duration::from_millis(550));
    r.click("delete everything");
    r.click("c comment");
    r.kind("only the cache");
    r.press(KeyCode::Enter);
    assert!(r.draw().join("\n").contains("└ only the cache"));
    assert!(answer.try_recv().is_err());
    r.click("s send");
    assert_eq!(answer.try_recv().unwrap().as_deref(), Some("keep"));
    assert!(r.sent.try_recv().is_err(), "waits for the refused turn to end");
    r.app.agent_event(FromAgent::Turn(Ok(StopReason::Cancelled)));
    let text = r.prompted();
    assert!(text.contains("> 1. delete everything\n\nonly the cache"), "{text}");
}

#[test]
fn approving_a_plan_still_asks_which_mode_comes_next() {
    let mut r = Rig::new(30, 24);
    r.working();
    let answer = r.ask_plan("# Plan");
    let screen = r.draw().join("\n");
    for (key, label) in r.app.review.as_ref().unwrap().actions() {
        assert!(screen.contains(&format!("{key} {label}")), "{label} is missing in\n{screen}");
    }
    std::thread::sleep(Duration::from_millis(550));
    r.click("a approve");
    assert!(answer.try_recv().is_err());
    std::thread::sleep(Duration::from_millis(550));
    r.click("2. Yes, ask");
    assert_eq!(answer.try_recv().unwrap().as_deref(), Some("ask"));
}

#[test]
fn closed_comments_survive_until_the_plan_is_reopened() {
    let mut r = Rig::new(80, 24);
    let _answer = r.ask_plan("# Plan");
    std::thread::sleep(Duration::from_millis(550));
    r.kind("chm");
    r.press(KeyCode::Enter);
    r.press(KeyCode::Esc);
    assert!(r.draw().join("").contains("Allow? Approve Plan"));
    r.kind("r");
    assert!(r.draw().join("").contains("└ hm"));
}

#[test]
fn an_agent_cannot_point_review_at_files_outside_its_plan_folder() {
    let root = tempfile::tempdir().unwrap();
    let plans = root.path().join("plans");
    std::fs::create_dir(&plans).unwrap();
    std::fs::write(root.path().join("secret"), "s").unwrap();
    std::fs::write(plans.join("plan.md"), "ok\u{1b}[2J").unwrap();
    std::os::unix::fs::symlink(root.path().join("secret"), plans.join("link.md")).unwrap();
    assert_eq!(read_inside(&plans, &plans.join("plan.md")).unwrap(), "ok");
    for bad in [plans.join("../secret"), plans.join("link.md"), root.path().join("secret")] {
        assert!(read_inside(&plans, &bad).is_err(), "{}", bad.display());
    }
}

#[test]
fn a_question_never_takes_the_unsent_prompt_as_its_answer() {
    let mut r = Rig::new(80, 24);
    r.kind("first");
    r.press(KeyCode::Enter);
    r.kind("queued");
    r.press(KeyCode::Enter);
    r.kind("half a prompt");
    let (tx, answer) = std::sync::mpsc::channel();
    r.app.agent_event(FromAgent::Question {
        message: "Which?".into(),
        schema: json!({"properties": {"q": {"type": "string", "title": "Which?"}}}),
        reply: Box::new(move |a| tx.send(a).unwrap()),
    });
    std::thread::sleep(Duration::from_millis(550));
    r.kind("blue");
    r.press(KeyCode::Enter);
    assert_eq!(serde_json::to_value(answer.try_recv().unwrap()).unwrap(), json!({"q": "blue"}));
    assert_eq!(r.app.composer.text, "half a prompt");
    r.press(KeyCode::Up);
    r.press(KeyCode::Up);
    assert_eq!(r.app.composer.text, "queued", "history survives");
    r.press(KeyCode::Down);
    r.press(KeyCode::Down);
    let question = json!({"properties": {"q": {"type": "string"}}});
    r.app.agent_event(FromAgent::Question { message: "?".into(), schema: question, reply: Box::new(|_| ()) });
    r.app.interrupt();
    assert_eq!(r.app.composer.text, "queued\nhalf a prompt", "stopping gives everything back");
}

fn on_bus(r: &mut Rig, path: &Path, agent: &str) {
    let bus = Bus::join(path, "/p".into(), agent, None, None).unwrap();
    r.app.use_bus(Ok(bus));
    r.app.agent_event(FromAgent::Ready { session: agent.into(), options: Vec::new() });
    r.app.tick();
}

#[test]
fn mail_wakes_an_idle_agent_but_never_carries_the_message() {
    let room = tempfile::tempdir().unwrap();
    let path = room.path().join("booth.db");
    let (mut a, mut b) = (Rig::new(80, 24), Rig::new(80, 24));
    on_bus(&mut a, &path, "claude");
    on_bus(&mut b, &path, "gemini");
    b.working();
    a.app.bus.as_mut().unwrap().send("gemini", "task", "SECRET PLAN", None).unwrap();
    b.app.tick();
    assert!(b.sent.try_recv().is_err(), "not while it works");
    let _answer = b.ask("ls");
    b.app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
    b.app.tick();
    assert!(b.sent.try_recv().is_err(), "not over an approval");
    b.app.cancel_panels();
    b.app.bus.as_mut().unwrap().rename("haiku-3").unwrap();
    b.app.tick();
    let text = b.prompted();
    assert!(text.contains("from claude. You are haiku-3 ") && !text.contains("SECRET"), "{text}");
    assert!(text.contains("answer with send_message") && text.contains("before replying"), "{text}");
    b.app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
    b.app.tick();
    assert!(b.sent.try_recv().is_err(), "rings once per message");
    assert!(b.draw().last().unwrap().contains("✉ 1"));
}

#[test]
fn messaging_tools_never_ask_but_everything_else_does() {
    let room = tempfile::tempdir().unwrap();
    let mut r = Rig::new(80, 24);
    let request = |server: &str| -> Box<RequestPermissionRequest> {
        serde_json::from_value(json!({"sessionId": "s1",
            "toolCall": {"toolCallId": "m", "title": "MCP Tool read_messages",
                "rawInput": {"Arguments": {}, "ServerName": server, "ToolName": "read_messages"}},
            "options": [{"optionId": "always", "name": "Always", "kind": "allow_always"},
                {"optionId": "once", "name": "Allow", "kind": "allow_once"}]}))
        .unwrap()
    };
    let (tx, answer) = std::sync::mpsc::channel();
    let ask = |r: &mut Rig, server: &str| {
        let tx = tx.clone();
        r.app.agent_event(FromAgent::Permission(request(server), Box::new(move |o| tx.send(o).unwrap())));
    };
    ask(&mut r, "booth");
    assert!(answer.try_recv().is_err(), "booth passed no tools in, so this isn't its own");
    r.app.cancel_panels();
    answer.try_recv().unwrap();
    on_bus(&mut r, &room.path().join("booth.db"), "gemini");
    ask(&mut r, "booth");
    assert_eq!(answer.try_recv().unwrap().as_deref(), Some("once"));
    ask(&mut r, "other");
    assert!(answer.try_recv().is_err());
    let u = json!({"sessionUpdate": "tool_call", "toolCallId": "m", "title": "x", "name": "run_command"});
    r.app.agent_event(FromAgent::Update(Box::new(serde_json::from_value(u).unwrap())));
    ask(&mut r, "booth");
    assert!(answer.try_recv().is_err(), "the call was announced as a different tool");
}

#[test]
fn every_window_shows_who_needs_you() {
    let room = tempfile::tempdir().unwrap();
    let path = room.path().join("booth.db");
    let (mut a, mut b) = (Rig::new(80, 24), Rig::new(80, 24));
    on_bus(&mut a, &path, "claude");
    on_bus(&mut b, &path, "gemini");
    b.app.input(Event::FocusLost);
    let _answer = b.ask("ls");
    b.app.tick();
    a.app.tick();
    assert!(a.draw().join("\n").contains("● gemini (p) needs you: Run it"));
    assert_eq!(b.app.notify, ["gemini needs you"]);
    b.app.cancel_panels();
    b.app.tick();
    a.app.tick();
    assert!(!a.draw().join("\n").contains("needs you"));
}

#[test]
fn prompts_queue_while_working_and_return_on_stop() {
    let mut r = Rig::new(80, 24);
    for text in ["one", "two"] {
        r.kind(text);
        r.press(KeyCode::Enter);
    }
    assert_eq!(r.prompted(), "one");
    assert!(r.sent.try_recv().is_err());
    r.press(KeyCode::Esc);
    assert!(matches!(r.sent.try_recv(), Ok(ToAgent::Cancel)));
    assert_eq!(r.app.composer.text, "two");
    r.app.agent_event(FromAgent::Turn(Ok(StopReason::Cancelled)));
    assert!(r.sent.try_recv().is_err());
}

#[test]
fn an_at_sign_picks_a_project_file() {
    let room = tempfile::tempdir().unwrap();
    for f in ["alpha.rs", "beta one.rs"] {
        std::fs::write(room.path().join(f), "x").unwrap();
    }
    let mut r = Rig::new(80, 24);
    r.app.cwd = room.path().into();
    let (tx, mut events) = unbounded_channel();
    r.app.attach.events = Some(tx);
    r.kind("read @");
    r.app.agent_event(events.blocking_recv().unwrap());
    r.kind("alp");
    assert!(r.draw().join("\n").contains("@alpha.rs"));
    r.press(KeyCode::Enter);
    assert_eq!(r.app.composer.text, "read @alpha.rs ", "enter picks, it doesn't send");
    r.kind("and @bet");
    r.click("@\"beta one.rs\"");
    r.press(KeyCode::Enter);
    let sent = r.blocks();
    assert_eq!(sent[0]["text"], "read @alpha.rs and @\"beta one.rs\" ");
    assert_eq!((&sent[1]["type"], &sent[1]["name"]), (&json!("resource_link"), &json!("alpha.rs")));
    assert!(sent[2]["uri"].as_str().unwrap().ends_with("/beta%20one.rs"));
}

#[test]
fn images_stay_with_their_prompt_through_queue_question_and_stop() {
    let mut r = Rig::new(80, 24);
    r.kind("first");
    r.press(KeyCode::Enter);
    r.blocks();
    r.image("AAAA");
    r.press(KeyCode::Enter);
    r.kind("half ");
    let schema = json!({"properties": {"q": {"type": "string"}}});
    r.app.agent_event(FromAgent::Question { message: "?".into(), schema, reply: Box::new(|_| ()) });
    r.image("BBBB");
    assert_eq!(r.app.composer.text, "", "an image never lands in an answer");
    r.app.interrupt();
    assert_eq!(r.app.composer.text, "[image 1]\nhalf [image 2]");
    r.image("CCCC");
    r.press(KeyCode::Backspace);
    assert_eq!(r.app.composer.text, "[image 1]\nhalf [image 2]", "one key removes an image");
    assert!(matches!(r.sent.try_recv(), Ok(ToAgent::Cancel)));
    r.app.agent_event(FromAgent::Turn(Ok(StopReason::Cancelled)));
    r.press(KeyCode::Enter);
    let sent = r.blocks();
    assert_eq!(
        (&sent[1]["data"], &sent[2]["data"], sent.as_array().unwrap().len()),
        (&json!("AAAA"), &json!("BBBB"), 3)
    );
}

#[test]
fn an_agent_without_images_is_never_sent_one_and_text_pastes_as_before() {
    let mut r = Rig::new(80, 24);
    r.image("AAAA");
    r.app.agent_event(FromAgent::Images(false));
    r.press(KeyCode::Enter);
    assert!(r.sent.try_recv().is_err());
    assert_eq!(r.app.composer.text, "[image 1]");
    r.ctrl('v');
    assert!(r.draw().last().unwrap().contains("doesn't take images"));
    r.app.composer.set(String::new());
    r.app.input(Event::Paste("a\r\nb".into()));
    assert_eq!(r.app.composer.text, "a\nb");
}

#[test]
fn the_prompt_can_be_changed_in_an_editor() {
    let mut r = Rig::new(80, 24);
    // A closed review must not swallow the result.
    r.app.open_review(Origin::Other, "x".into(), "x".into());
    r.app.reviewing = false;
    r.kind("draft");
    r.ctrl('g');
    assert_eq!(r.app.edit.take().as_deref(), Some("draft"));
    r.app.edited(Ok("longer\u{1b}[2J\ndraft\n".into()));
    assert_eq!(r.app.composer.text, "longer\ndraft");
    r.ctrl('g');
    r.app.edited(Err("no".into()));
    assert_eq!(r.app.composer.text, "longer\ndraft");
}

#[test]
fn shift_tab_never_reaches_bypass() {
    let mut r = Rig::new(80, 24);
    let option = |current: &str| -> Value {
        json!([{"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": current,
            "options": [{"value": "auto", "name": "Auto"}, {"value": "bypassPermissions", "name": "Bypass"}]}])
    };
    r.app.agent_event(FromAgent::Options(serde_json::from_value(option("auto")).unwrap()));
    r.press(KeyCode::BackTab);
    assert!(matches!(r.sent.try_recv(), Ok(ToAgent::Set { value, .. }) if value == "auto"));
}

#[test]
fn every_size_draws() {
    for (w, h) in [(1, 1), (19, 7), (20, 8), (25, 9), (200, 60)] {
        let mut r = Rig::new(w, h);
        r.say("# Hi\n\n> - quote\n>   ```\n>   code\n>   ```\n\n| a | b |\n|---|---|\n| 1 | 2 |");
        let _answer = r.ask("x\ny\nz");
        r.kind("wide 漢字 text");
        r.draw();
        let _plan = r.ask_plan("# Plan\n\n```\nx\n```");
        r.app.open_review(Origin::Other, "x".into(), "# 漢字 long line here\n\ny".into());
        r.app.input(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        r.kind("cx");
        r.draw();
    }
}

/// The app and the real connection code, talking to the scripted agent process.
struct Live {
    rig: Rig,
    events: UnboundedReceiver<FromAgent>,
    agent: tokio::task::JoinHandle<()>,
}

impl Live {
    fn start(resume: Option<&str>) -> Self {
        Self::with(resume, &[])
    }
    fn with(resume: Option<&str>, args: &[&str]) -> Self {
        Self::example("mock_agent", resume, args)
    }
    fn example(name: &str, resume: Option<&str>, args: &[&str]) -> Self {
        let mut rig = Rig::new(60, 40);
        let (commands, rx) = unbounded_channel();
        let (tx, events) = unbounded_channel();
        let clipboard = Box::new(|_: &str| Ok(()));
        rig.app = App::new("mock".into(), "/".into(), Some("auto".into()), commands, clipboard);
        // Cargo puts examples next to the folder holding the test binary.
        let exe = std::env::current_exe().unwrap();
        let agent = exe.parent().unwrap().parent().unwrap().join("examples").join(name);
        let command = [agent.to_str().unwrap()].iter().chain(args).map(|a| a.to_string()).collect();
        let config = crate::config::AgentConfig { command, mode: None, ask_mode: None };
        let agent = tokio::spawn(crate::agent::run(config, "/".into(), resume.map(Into::into), None, None, rx, tx));
        Self { rig, events, agent }
    }
    async fn see(&mut self, text: &str) -> String {
        let wait = async {
            loop {
                let screen = self.rig.draw().join("\n");
                if screen.contains(text) {
                    return screen;
                }
                match self.events.recv().await {
                    Some(e) => self.rig.app.agent_event(e),
                    None => panic!("agent gone, never saw {text:?} in\n{screen}"),
                }
            }
        };
        match tokio::time::timeout(Duration::from_secs(10), wait).await {
            Ok(screen) => screen,
            Err(_) => panic!("never saw {text:?} in\n{}", self.rig.draw().join("\n")),
        }
    }
    fn prompt(&mut self, text: &str) {
        self.rig.kind(text);
        self.rig.press(KeyCode::Enter);
    }
}

/// Every step the guide of `booth tour` asks for, up to those that need two agents.
#[tokio::test(flavor = "multi_thread")]
async fn the_tour_goes_on_when_the_user_does_what_the_guide_says() {
    let mut l = Live::example("guide", None, &[]);
    l.see("1 of 5").await;

    l.prompt("fix the failing test");
    l.see("Run the tests").await;
    settle();
    l.rig.press(KeyCode::Char('1'));
    l.see("2 of 5").await;
    l.see("ready").await;

    l.prompt("plan a coupon feature");
    l.see("Review your plan").await;
    settle();
    (0..3).for_each(|_| l.rig.press(KeyCode::Down));
    l.rig.press(KeyCode::Char('c'));
    l.rig.kind("in which order?");
    l.rig.press(KeyCode::Enter);
    l.rig.press(KeyCode::Char('s'));
    l.see("Step 2 changed").await;
    settle();
    l.rig.press(KeyCode::Char('a'));
    l.rig.press(KeyCode::Char('a'));
    settle();
    l.rig.press(KeyCode::Char('1'));
    l.see("3 of 5").await;
    l.see("ready").await;

    l.prompt("use subagents to check the code");
    l.see("tests ● working").await;
    l.see("4 of 5").await;
    l.see("ready").await;

    l.prompt("next");
    l.see("5 of 5").await;
    l.see("ready").await;
    // Without a reviewer, the tour goes back a step.
    l.prompt("ask reviewer to check the fix");
    l.see("no agent called reviewer yet").await;
    l.see("ready").await;

    l.prompt("fix it");
    l.see("working").await;
    l.rig.press(KeyCode::Esc);
    l.see("Stopped.").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn switching_sessions_closes_one_agent_then_resumes_the_other_without_the_context() {
    let room = tempfile::tempdir().unwrap();
    let store = room.path().join("booth.db");
    let mock = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().join("examples/mock_agent");
    let open = |resume: Option<&str>| {
        let (agent, folder) = ("mock".into(), room.path().into());
        let launch = Launch { agent, resume: resume.map(Into::into), name: None, model: None, folder };
        let config = config::AgentConfig {
            command: vec![mock.to_string_lossy().into()],
            mode: Some("auto".into()),
            ask_mode: None,
        };
        let ready = launch.prepare(config, &store).unwrap();
        // Before the agent: it could inherit the pipe of the `git` this runs, and keep it open.
        let mut rig = Rig::new(80, 40);
        let (app, events, agent) = crate::start(ready, Some("the notes".into()));
        rig.app = app;
        Live { rig, events, agent }
    };
    let mut l = open(None);
    l.see("Auto").await;
    l.prompt("hello");
    l.see("[ Copy ]").await;
    l.see("ready").await;
    let first = l.rig.app.session.clone().unwrap();
    let (mut picker, _asks) = crate::picker::tests::fake("");
    picker.found(vec![crate::picker::tests::hit("mock", "old-1", "Old", room.path())]);
    l.rig.app.picker = Some(picker);
    l.rig.press(KeyCode::Enter);
    let chosen = l.rig.app.switch.take().expect("nothing is unfinished");
    crate::picker::check(&chosen, &store).unwrap();
    crate::close(l.rig.app, l.agent).await;
    assert!(!Bus::is_open(&store, "mock", &first).unwrap());

    let mut l = open(Some(&chosen.id));
    let screen = l.see("old answer").await;
    assert!(!screen.contains("hello"), "{screen}");
    l.see("Auto").await;
    assert!(Bus::is_open(&store, "mock", "old-1").unwrap());
    l.prompt("blocks only mine");
    let screen = l.see("got text: blocks only mine").await;
    assert!(!screen.contains("the notes"), "{screen}");
    crate::close(l.rig.app, l.agent).await;
}

/// Keys pressed in a menu before any agent runs.
fn keys(codes: &[KeyCode]) -> UnboundedReceiver<Event> {
    let (tx, input) = unbounded_channel();
    codes.iter().for_each(|c| tx.send(Event::Key(KeyEvent::new(*c, KeyModifiers::NONE))).unwrap());
    // Without more keys the menu ends as if the terminal had closed, so a test can't hang.
    input
}

/// Start what was chosen, as a window does, with the mock as every agent's program.
fn open_chosen(launch: Launch, store: &Path) -> Live {
    let mock = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().join("examples/mock_agent");
    let config =
        config::AgentConfig { command: vec![mock.to_string_lossy().into()], mode: Some("auto".into()), ask_mode: None };
    let mut rig = Rig::new(80, 40);
    let (app, events, agent) = crate::start(launch.prepare(config, store).unwrap(), None);
    rig.app = app;
    Live { rig, events, agent }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_agent_chosen_in_the_menu_starts_and_is_selected_next_time() {
    let room = tempfile::tempdir().unwrap();
    let store = room.path().join("booth.db");
    let menu = || {
        let agents =
            ["claude", "gemini", "qwen"].map(|a| (a.to_owned(), (a == "gemini").then(|| "Can't find it".into())));
        crate::menu::Menu::new(agents.to_vec(), &crate::bus::agents_used(&store).unwrap_or_default())
    };
    let none = || crate::models::tests::models(&[]);
    let mut screen = Terminal::new(TestBackend::new(60, 10)).unwrap();
    for quit in [&[KeyCode::Esc, KeyCode::Enter][..], &[KeyCode::Down, KeyCode::Enter]] {
        let chosen = crate::choose(&mut screen, &mut keys(quit), menu(), &mut none()).await.unwrap();
        assert_eq!(chosen, None, "esc, or an agent that isn't installed");
    }
    assert!(!store.exists(), "nothing was started, or even registered");

    let down = [KeyCode::Down, KeyCode::Down, KeyCode::Enter];
    let (agent, model) = crate::choose(&mut screen, &mut keys(&down), menu(), &mut none()).await.unwrap().unwrap();
    assert_eq!((agent.as_str(), model), ("qwen", None));
    let mut l =
        open_chosen(Launch { agent, resume: None, name: None, model: None, folder: room.path().into() }, &store);
    l.see("Auto").await;
    assert_eq!(l.rig.app.agent, "qwen");
    crate::close(l.rig.app, l.agent).await;

    let next = crate::choose(&mut screen, &mut keys(&[KeyCode::Enter]), menu(), &mut none()).await.unwrap();
    assert_eq!(next, Some(("qwen".into(), None)), "enter is enough");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_chosen_at_the_start_resumes_with_its_own_agent() {
    use crate::picker::tests::{fake, hit};
    let room = tempfile::tempdir().unwrap();
    let store = room.path().join("booth.db");
    // Only configured agents can be started, whatever the index says.
    let can_open = |s: &crate::history::Session| {
        crate::picker::check(s, &store)?;
        anyhow::ensure!(s.agent == "gemini", "No agent called \"{}\"", s.agent);
        Ok(())
    };
    let picker = || {
        let (mut picker, asks) = fake("");
        let evil = hit("sh -c \u{1b}[2Jboo", "old-2", "Evil \u{1b}]0;OWNED\u{7}title", room.path());
        picker.found(vec![evil, hit("gemini", "old-1", "Old", room.path())]);
        (picker, asks)
    };
    let mut screen = Terminal::new(TestBackend::new(70, 12)).unwrap();
    let (list, _asks) = picker();
    let refused = crate::pick(&mut screen, &mut keys(&[KeyCode::Enter]), list, can_open).await.unwrap();
    assert!(refused.is_none());
    let shown: String = screen.backend().buffer().content().iter().map(|c| c.symbol()).collect();
    assert!(shown.contains("No agent called") && shown.contains("Evil title"), "{shown}");
    assert!(!shown.contains('\u{1b}') && !shown.contains("[2J") && !shown.contains("OWNED"), "{shown}");
    let (list, _asks) = picker();
    let quit = [KeyCode::Down, KeyCode::Esc, KeyCode::Enter];
    assert!(crate::pick(&mut screen, &mut keys(&quit), list, can_open).await.unwrap().is_none());

    let (list, _asks) = picker();
    let down = [KeyCode::Down, KeyCode::Enter];
    let chosen = crate::pick(&mut screen, &mut keys(&down), list, can_open).await.unwrap().unwrap();
    let mut l = open_chosen(chosen.into(), &store);
    l.see("old answer").await;
    assert_eq!(l.rig.app.agent, "gemini");
    assert!(Bus::is_open(&store, "gemini", "old-1").unwrap());
    crate::close(l.rig.app, l.agent).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_usage_limit_on_the_wire_makes_a_handoff_use_the_fallback() {
    let (room, _a, mut b) = pair();
    let mut l = Live::start(None);
    l.rig.app.use_bus(Ok(Bus::join(&room.path().join("booth.db"), "/p".into(), "mock", None, None).unwrap()));
    l.rig.app.cwd = room.path().join("repo");
    l.see("Auto").await;
    l.prompt("fix the parser");
    l.see("[ Copy ]").await;
    l.see("ready").await;
    l.prompt(":handoff gemini");
    l.see("Quota exceeded").await;
    l.rig.delivered();
    let mail = b.mail();
    assert!(mail.contains("fix the parser") && !mail.contains("hit your limit"), "{mail}");
}

#[test]
fn handoff_waits_for_the_agent_and_lets_a_queued_prompt_follow() {
    let (_room, mut a, mut b) = pair();
    a.run("first");
    a.prompted();
    a.run(":handoff gemini");
    assert!(a.draw().last().unwrap().contains("Wait for the agent"));
    assert!(a.sent.try_recv().is_err() && a.app.handoff.is_none());
    a.app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
    a.run(":handoff gemini");
    a.prompted();
    a.run("queued");
    a.say("the summary");
    a.app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
    assert_eq!(a.prompted(), "queued");
    assert!(b.mail().contains("the summary"));
}

#[test]
fn text_from_an_agent_never_attaches_a_file() {
    let (_room, mut a, mut b) = pair();
    b.app.cwd = a.app.cwd.clone();
    for name in ["secret", "mine"] {
        std::fs::write(a.app.cwd.join(name), "x").unwrap();
    }
    a.run(":handoff gemini");
    assert_eq!(a.blocks().as_array().unwrap().len(), 1, "the request for a summary");
    a.say("see @secret for the rest");
    a.app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
    b.app.tick();
    assert_eq!(b.blocks().as_array().unwrap().len(), 1, "the notice that it arrived");

    // A review quotes the agent three ways: the heading, the lines and an edit's surroundings.
    a.app.open_review(Origin::Other, "it".into(), "# see @secret\nold @secret\n @secret\nlast".into());
    a.press(KeyCode::Down);
    a.kind("clook at @mine");
    a.press(KeyCode::Enter);
    a.app.edited(Ok("# see @secret\nold @secret\n @secret\nnew".into()));
    a.press(KeyCode::Char('s'));
    let sent = a.blocks();
    let text = sent[0]["text"].as_str().unwrap();
    assert!(text.matches("@secret").count() >= 4 && text.contains("+new"), "{text}");
    assert_eq!((sent.as_array().unwrap().len(), &sent[1]["name"]), (2, &json!("mine")), "only the user's own words");
}

#[test]
fn a_plan_file_up_for_review_closes_a_search() {
    let mut r = Rig::new(80, 24);
    r.kind("draft");
    r.ctrl('f');
    // What the end of agy's turn does once it has read the file, which is in the real home folder.
    r.app.open_review(Origin::File, "your plan".into(), "# The plan".into());
    r.app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
    assert!(r.draw().join("\n").contains("The plan"));
    assert!(r.app.searching.is_none());
    assert_eq!(r.app.composer.text, "draft");
}

#[test]
fn an_image_or_the_editor_never_ends_up_in_a_search() {
    let mut r = Rig::new(80, 24);
    r.kind("draft ");
    r.ctrl('f');
    r.image("AAAA");
    r.ctrl('v');
    r.ctrl('g');
    assert!(r.app.edit.is_none());
    assert_eq!(r.app.composer.text, ":find ");
    let schema = json!({"properties": {"q": {"type": "string"}}});
    r.app.agent_event(FromAgent::Question { message: "?".into(), schema, reply: Box::new(|_| ()) });
    assert_eq!(r.app.composer.text, "");
    r.app.cancel_panels();
    r.app.agent_event(FromAgent::Options(Vec::new()));
    assert_eq!(r.app.composer.text, "draft [image 1]");
}

#[test]
fn switching_asks_before_anything_is_lost() {
    use crate::picker::tests::{fake, hit};
    let choose = |r: &mut Rig| {
        let (mut picker, _asks) = fake("");
        picker.found(vec![hit("claude", "a", "A", Path::new("/")), hit("claude", "b", "B", Path::new("/"))]);
        r.app.picker = Some(picker);
        r.press(KeyCode::Enter);
    };
    let mut r = Rig::new(100, 24);
    choose(&mut r);
    assert!(r.app.switch.take().is_some(), "nothing to lose");
    r.app.picker = None;

    r.run("work");
    r.run("queued");
    choose(&mut r);
    assert!(r.app.switch.is_none());
    assert!(r.draw().last().unwrap().contains("still working. Press enter again"));
    r.press(KeyCode::Down);
    r.press(KeyCode::Enter);
    assert!(r.app.switch.is_none(), "agreeing covers one session only");
    r.press(KeyCode::Enter);
    assert_eq!(r.app.switch.take().unwrap().id, "b");

    r.app.state = State::Idle;
    choose(&mut r);
    assert!(r.app.switch.is_none() && r.draw().last().unwrap().contains("queued prompt"));
    r.app.switch_armed.as_mut().unwrap().1 -= CONFIRM;
    r.press(KeyCode::Enter);
    assert!(r.app.switch.is_none(), "a late second press asks again");
    (r.app.picker, r.app.switch_armed) = (None, None);
    r.app.queue.clear();

    // Opening the picker from the search box leaves the draft behind it.
    r.kind("draft");
    r.ctrl('f');
    r.app.composer.set(":resume".into());
    r.press(KeyCode::Enter);
    choose(&mut r);
    assert!(r.app.switch.is_none() && r.draw().last().unwrap().contains("Your prompt isn't sent"));
    r.press(KeyCode::Esc);
    assert_eq!(r.app.composer.text, "draft");
}

#[test]
fn an_approval_that_was_hidden_ignores_the_first_keys_after_it_shows() {
    let uncover: [fn(&mut Rig); 4] = [
        |r| r.press(KeyCode::Esc),
        |r| r.press(KeyCode::Esc),
        |r| r.app.edited(Ok("x".into())),
        // Answers the approval in front of it.
        |r| r.press(KeyCode::Char('2')),
    ];
    for (way, uncover) in uncover.into_iter().enumerate() {
        let mut r = Rig::new(80, 24);
        let _first = (way == 3).then(|| r.ask("first"));
        match way {
            0 => r.app.picker = Some(crate::picker::tests::fake("").0),
            1 => r.app.open_review(Origin::Other, "x".into(), "x".into()),
            _ => {}
        }
        let answer = r.ask("rm -rf build");
        std::thread::sleep(Duration::from_millis(550));
        uncover(&mut r);
        assert!(r.draw().join("\n").contains("rm -rf build"), "way {way}");
        r.press(KeyCode::Char('1'));
        assert!(answer.try_recv().is_err(), "way {way}");
        std::thread::sleep(Duration::from_millis(550));
        r.press(KeyCode::Char('1'));
        assert_eq!(answer.try_recv().unwrap().as_deref(), Some("y"), "way {way}");
    }
}

#[tokio::test]
async fn messages_open_over_the_agent_and_never_answer_its_approval() {
    let room = tempfile::tempdir().unwrap();
    let path = room.path().join("booth.db");
    let (mut a, mut b) = (Rig::new(80, 24), Rig::new(80, 24));
    on_bus(&mut a, &path, "claude");
    on_bus(&mut b, &path, "gemini");
    a.app.bus.as_mut().unwrap().send("gemini", "task", "look at the parser", None).unwrap();
    a.kind(":messages parser");
    a.press(KeyCode::Enter);
    let mut screen = String::new();
    while !screen.contains("claude: look at the parser") {
        let news = tokio::time::timeout(Duration::from_secs(10), a.app.search_results());
        news.await.unwrap_or_else(|_| panic!("nothing came:\n{screen}"));
        screen = a.draw().join("\n");
    }
    let answer = a.ask("rm -rf build");
    std::thread::sleep(Duration::from_millis(550));
    a.press(KeyCode::Char('1'));
    assert!(a.draw().join("\n").contains("The agent needs an answer"));
    a.press(KeyCode::Esc);
    assert!(a.draw().join("\n").contains("rm -rf build"));
    a.press(KeyCode::Char('1'));
    assert!(answer.try_recv().is_err(), "it only just came on screen");
}

#[test]
fn a_window_stays_open_to_the_others_while_an_editor_blocks_it() {
    let room = tempfile::tempdir().unwrap();
    let path = room.path().join("booth.db");
    let mut r = Rig::new(80, 24);
    on_bus(&mut r, &path, "claude");
    let open = || Bus::is_open(&path, "claude", "claude").unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    let forget = || assert_eq!(db.execute("UPDATE sessions SET seen = 0", []).unwrap(), 1);
    r.app.while_away(|| {
        for _ in 0..2 {
            forget();
            let start = Instant::now();
            while !open() {
                assert!(start.elapsed() < Duration::from_secs(5), "never seen again");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    });
    r.app.bus.as_ref().unwrap().leave().unwrap();
    std::thread::sleep(Duration::from_millis(2200));
    assert!(!open(), "it stops when the editor returns");
}

#[test]
fn an_image_queued_behind_a_quote_keeps_its_place() {
    let mut r = Rig::new(80, 24);
    r.image("AAAA");
    r.app.composer.set(String::new());
    r.app.queue.extend(["why?\n> quoted".into(), "look [image 1]".into()]);
    (0..20).for_each(|_| r.image("BBBB"));
    assert_eq!(r.app.attach.check("look [image 1]"), Ok(()));
}

#[test]
fn a_quoted_image_marker_attaches_nothing() {
    let mut r = Rig::new(80, 24);
    r.image("AAAA");
    r.image("BBBB");
    r.press(KeyCode::Backspace);
    r.press(KeyCode::Backspace);
    r.app.open_review(Origin::Other, "it".into(), "see [image 1]".into());
    r.kind("cand [image 2]");
    r.press(KeyCode::Enter);
    r.press(KeyCode::Char('s'));
    let sent = r.blocks();
    assert!(sent[0]["text"].as_str().unwrap().contains("> see [image 1]"));
    assert_eq!((sent.as_array().unwrap().len(), &sent[1]["data"]), (2, &json!("BBBB")), "only the user's own");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_whole_session_with_a_real_process() {
    let mut l = Live::start(None);
    l.see("Auto").await;
    l.prompt("hello");
    l.see("[ Copy ]").await;
    l.see("ready").await;

    l.prompt("ask");
    l.see("rm -rf ./build").await;
    std::thread::sleep(Duration::from_millis(550));
    l.rig.click("2. No");
    l.see("\"optionId\":\"no\"").await;
    l.see("ready").await;

    l.prompt("hang");
    l.see("working on it").await;
    l.rig.press(KeyCode::Esc);
    l.see("Stopped.").await;

    l.rig.app.agent_event(FromAgent::Found(Found::Image(Ok(("AAAA".into(), None)))));
    let file = std::env::current_exe().unwrap();
    l.rig.app.composer.set(format!("blocks [image 1] @{}", file.display()));
    l.rig.press(KeyCode::Enter);
    l.see("got text resource_link image").await;

    l.prompt("hostile");
    let screen = l.see("echo hidden").await;
    assert!(screen.contains("still here") && !screen.contains("OWNED") && !screen.contains('\u{1b}'));
}

#[tokio::test(flavor = "multi_thread")]
async fn resuming_replays_and_a_crash_says_how_to_return() {
    let mut l = Live::start(Some("mock-1"));
    let screen = l.see("old answer").await;
    assert!(screen.contains("❯ old question"), "{screen}");
    l.see("Auto").await;
    let timed = |l: &Live| l.rig.app.transcript.items().filter(|i| matches!(i, Item::Time { .. })).count();
    assert_eq!(timed(&l), 0, "a replayed message never gets the time it was loaded");
    l.prompt("crash");
    l.see("booth mock --resume mock-1").await;
    assert_eq!(timed(&l), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn usage_from_the_wire_shows_on_the_status_line() {
    let mut l = Live::start(None);
    l.rig.screen = Terminal::new(TestBackend::new(100, 20)).unwrap();
    l.see("Auto").await;
    l.prompt("usage");
    l.see("ctx:50/100  [5h:40%]").await;
}

#[test]
fn status_line_follows_config_and_survives_absurd_numbers() {
    let mut r = Rig::new(80, 10);
    let update = json!({"sessionUpdate": "usage_update", "used": u64::MAX, "size": 100});
    r.app.agent_event(FromAgent::Update(Box::new(serde_json::from_value(update).unwrap())));
    assert!(r.draw().join("\n").contains("ctx:"));
    let order: Vec<crate::status::Segment> = serde_json::from_value(json!(["folder", "agent"])).unwrap();
    r.app.status = Status::new(&order).unwrap();
    let screen = r.draw().join("\n");
    assert!(screen.contains("mock") && !screen.contains("ctx:"), "{screen}");
}

#[test]
fn the_status_line_wraps_and_names_the_model_behind_the_default() {
    let mut r = Rig::new(44, 20);
    let options = json!([{"id": "model", "name": "Model", "category": "model", "type": "select",
        "currentValue": "default", "options": [
            {"value": "default", "name": "Default (recommended)"}, {"value": "opus", "name": "Opus"}]},
        {"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": "auto",
            "options": [{"value": "auto", "name": "Auto"}]}]);
    let options: Vec<SessionConfigOption> = serde_json::from_value(options).unwrap();
    r.app.agent_event(FromAgent::Ready { session: "s1".into(), options: options.clone() });
    assert!(r.draw().join("\n").contains("default model"));
    let update = json!({"sessionUpdate": "usage_update", "used": 79_300, "size": 1_000_000, "_meta": {
        "_claude/model": "claude-opus-5-6",
        "_claude/rateLimit": {"unifiedWindows": {"five_hour": {"utilization": 0.25}, "seven_day": {"utilization": 0.9}}}}});
    r.app.agent_event(FromAgent::Update(Box::new(serde_json::from_value(update).unwrap())));
    let screen = r.draw();
    let all = screen.join("\n");
    for part in ["Opus 5.6", "ctx:79.3k/1M", "[5h:25% 7d:90%]", "ready"] {
        assert!(all.contains(part), "{part} is missing:\n{all}");
    }
    assert!(screen[19].starts_with(" ▸▸ Auto (shift+tab to cycle)"), "{all}");
    let color = |r: &Rig, text| r.screen.backend().buffer()[find(&screen, text)].fg;
    assert_eq!((color(&r, "79.3k"), color(&r, "90%")), (Color::Cyan, Color::Red));
    r.app.agent_event(FromAgent::Options(options));
    assert!(!r.draw().join("\n").contains("Opus 5.6"), "the model may have changed");
}

#[test]
fn an_agent_that_starts_without_models_says_so() {
    let setting = |id: &str| {
        json!({"id": id, "name": id, "category": id, "type": "select", "currentValue": "a",
            "options": [{"value": "a", "name": "A"}]})
    };
    let start = |ids: &[&str]| {
        let mut r = Rig::new(100, 20);
        let options = serde_json::from_value(ids.iter().map(|id| setting(id)).collect()).unwrap();
        r.app.agent_event(FromAgent::Ready { session: "s1".into(), options });
        r
    };
    let said = |r: &mut Rig| r.draw().join("\n").matches("sent no list of models").count();
    let mut r = start(&["mode"]);
    assert_eq!(said(&mut r), 1);
    r.run(":model");
    assert_eq!(said(&mut r), 2);
    assert!(!r.draw().join("\n").contains("There's no :model"));
    for ids in [&["mode", "model"][..], &[]] {
        assert_eq!(said(&mut start(ids)), 0, "{ids:?}");
    }
}

#[tokio::test]
async fn gemini_quota_shows_on_the_status_line_and_follows_model_changes() {
    let room = tempfile::tempdir().unwrap();
    let ran = room.path().join("ran");
    let payload = json!({
        "status": "SUCCESS",
        "command": {"data": {"groups": [
            {
                "name": "Gemini Models",
                "description": "Models within this group: Gemini Neon",
                "buckets": [
                    {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.6},
                    {"id": "gemini-5h", "window": "5h", "remaining_fraction": 0.75}
                ]
            },
            {
                "name": "Claude and GPT models",
                "description": "Models within this group: Claude Opus 5.5",
                "buckets": [
                    {"id": "3p-weekly", "window": "weekly", "remaining_fraction": 1.0},
                    {"id": "3p-5h", "window": "5h", "remaining_fraction": 0.1}
                ]
            }
        ]}}
    });
    let script = format!("touch '{}'; printf '%s' '{}'", ran.display(), payload.to_string().replace('\'', r"'\''"));
    let options = |current: &str| -> Vec<SessionConfigOption> {
        serde_json::from_value(json!([{"id": "model", "name": "Model", "category": "model", "type": "select",
            "currentValue": current, "options": [
                {"value": "gemini-4-neon", "name": "Gemini Neon"},
                {"value": "claude-opus-5-5", "name": "Claude Opus 5.5"}]}]))
        .unwrap()
    };

    // Without the `usage` segment, the quota command never runs.
    let mut hidden = Rig::new(80, 10);
    let order: Vec<crate::status::Segment> = serde_json::from_value(json!(["agent", "model"])).unwrap();
    hidden.app.status = Status::new(&order).unwrap();
    hidden.app.quota = Some(crate::status::Quota::new(PathBuf::from("sh"), vec!["-c".into(), script.clone()]));
    hidden.app.agent_event(FromAgent::Ready { session: "g0".into(), options: options("gemini-4-neon") });
    hidden.app.poll_status();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!ran.exists());

    // With `usage` enabled, Ready triggers a fetch and switching models switches the shown group at once.
    let mut r = Rig::new(90, 12);
    r.app.quota = Some(crate::status::Quota::new(PathBuf::from("sh"), vec!["-c".into(), script]));
    r.app.agent_event(FromAgent::Ready { session: "g1".into(), options: options("gemini-4-neon") });
    for _ in 0..500 {
        r.app.poll_status();
        if r.draw().join("\n").contains("[5h:25% 7d:40%]") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let screen = r.draw().join("\n");
    assert!(screen.contains("Gemini Neon") && screen.contains("[5h:25% 7d:40%]"), "{screen}");

    r.app.agent_event(FromAgent::Options(options("claude-opus-5-5")));
    let switched = r.draw().join("\n");
    assert!(switched.contains("Claude Opus 5.5") && switched.contains("[5h:90% 7d:0%]"), "{switched}");
}

#[test]
fn reloading_keeps_the_session() {
    let room = tempfile::tempdir().unwrap();
    let mut r = Rig::new(90, 20);
    r.app.use_bus(Ok(Bus::join(&room.path().join("booth.db"), "/p".into(), "mock", Some("helper"), None).unwrap()));
    let args = |r: &Rig| crate::launch::write(&[r.app.launch()], 0).unwrap();
    r.run(":reload");
    assert!(r.app.reload);
    assert_eq!(args(&r), ["mock", "--name", "helper"], "there's nothing to resume yet");
    r.app.resumed = Some("s0".into());
    assert_eq!(args(&r), ["mock", "--resume", "s0"]);
    r.app.resumed = None;
    r.app.reload_refused("bad\u{1b}[2J config");
    assert!(!r.app.reload && r.draw().join("\n").contains("nothing was closed. bad config"));
    r.run("hello");
    assert_eq!(args(&r), ["mock", "--resume", "s1"]);
    r.app.session = Some("--name=x; rm".into());
    assert_eq!(args(&r), ["mock", "--name", "helper"], "an agent can't add arguments");

    // One that only ever answered other agents.
    let mut woken = Rig::new(90, 20);
    on_bus(&mut woken, &room.path().join("booth.db"), "qwen");
    r.app.bus.as_mut().unwrap().send("qwen", "task", "look", None).unwrap();
    woken.app.tick();
    assert!(woken.prompted().contains("from helper"));
    assert_eq!(args(&woken), ["mock", "--resume", "qwen"]);
}

#[test]
fn a_new_version_says_so_once() {
    let mut r = Rig::new(80, 20);
    r.app.greeting = crate::new_version(Duration::from_secs(130));
    for _ in 0..2 {
        r.app.agent_event(FromAgent::Ready { session: "s1".into(), options: Vec::new() });
    }
    assert_eq!(r.draw().join("\n").matches("new booth, installed 2 minutes ago").count(), 1);
    assert_eq!(crate::new_version(Duration::from_secs(3600)), None);
}

#[test]
fn the_button_under_the_pointer_lights_up() {
    let mut r = Rig::new(60, 20);
    r.say("```sh\nls\n```");
    let (x, y) = find(&r.draw(), "[ Copy ]");
    let lit = |r: &mut Rig| {
        r.draw();
        let cells = r.screen.backend().buffer().content().iter();
        cells.filter(|c| c.modifier.contains(Modifier::REVERSED)).map(|c| c.symbol()).collect::<String>()
    };
    assert_eq!(lit(&mut r), "");
    r.mouse(MouseEventKind::Moved, x + 3, y);
    assert_eq!(lit(&mut r), "[ Copy ]");
    r.mouse(MouseEventKind::Moved, x, y + 1);
    assert_eq!(lit(&mut r), "");
    r.mouse(MouseEventKind::Moved, x, y);
    r.app.input(Event::FocusLost);
    assert_eq!(lit(&mut r), "", "the pointer may have left the window");
}

#[test]
fn a_pasted_image_is_shown_in_the_prompt_and_then_in_the_conversation() {
    let mut r = Rig::new(60, 30);
    r.app.agent_event(FromAgent::Images(true));
    let thumb = crate::thumb::Thumb::new(&crate::thumb::tests::sample(80, 40)).map(std::sync::Arc::new);
    r.app.agent_event(FromAgent::Found(Found::Image(Ok(("AAAA".into(), thumb)))));
    let red = |r: &mut Rig| {
        r.draw();
        r.screen.backend().buffer().content().iter().filter(|c| c.fg == Color::Rgb(255, 0, 0)).count()
    };
    assert!(red(&mut r) > 0 && r.draw().join("\n").contains("[image 1]"));
    r.press(KeyCode::Backspace);
    assert_eq!(red(&mut r), 0, "removed with its marker");
    r.kind("see [image 1]");
    r.press(KeyCode::Enter);
    assert!(red(&mut r) > 0);
    r.screen = Terminal::new(TestBackend::new(20, 8)).unwrap();
    r.draw();
}

#[test]
fn a_pasted_path_becomes_the_image_or_stays_as_text() {
    let mut r = Rig::new(100, 30);
    let (tx, mut events) = unbounded_channel();
    r.app.attach.events = Some(tx);
    r.app.agent_event(FromAgent::Images(true));
    let room = tempfile::tempdir().unwrap();
    let path = |name: &str| room.path().join(name).display().to_string();
    std::fs::write(path("shot.png"), crate::thumb::tests::sample(80, 40)).unwrap();
    let mut paste = |r: &mut Rig, name: &str| {
        r.app.input(Event::Paste(format!("{} ", path(name))));
        r.app.agent_event(events.blocking_recv().unwrap());
        r.app.composer.take()
    };
    assert_eq!(paste(&mut r, "shot.png"), "[image 1]");
    assert_eq!(paste(&mut r, "gone.png"), format!("{} ", path("gone.png")));
    r.app.agent_event(FromAgent::Images(false));
    r.app.input(Event::Paste(path("shot.png")));
    assert_eq!(r.app.composer.text, path("shot.png"), "this agent takes no images");
}

fn long_talk(r: &mut Rig) {
    let filler = |n: usize| (0..n).map(|i| format!("filler {i}")).collect::<Vec<_>>().join("\n\n");
    r.say(&format!("{}\n\nthe Old Marker\n\n{}\n\nanother old marker here\n\n{}", filler(30), filler(30), filler(30)));
    r.draw();
}

fn find_via_keys(r: &mut Rig, words: &str) {
    r.kind(&format!(":find {words}"));
    r.press(KeyCode::Enter);
    r.draw();
}

#[test]
fn find_brings_an_old_match_into_view_then_goes_older_and_wraps() {
    let mut r = Rig::new(80, 24);
    long_talk(&mut r);
    assert!(!r.draw().join("\n").contains("old marker"));
    find_via_keys(&mut r, "OLD MARKER");
    let s = r.draw().join("\n");
    assert!(s.contains("another old marker here") && !s.contains("the Old Marker"), "{s}");
    r.kind(":find");
    r.press(KeyCode::Enter);
    let s = r.draw().join("\n");
    assert!(s.contains("the Old Marker"), "{s}");
    r.kind(":find");
    r.press(KeyCode::Enter);
    assert!(r.draw().join("\n").contains("another old marker here"), "wraps to the newest");
}

#[test]
fn find_sees_a_phrase_split_by_wrapping() {
    let mut r = Rig::new(40, 24);
    r.say(&format!(
        "{}\n\nalpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima mike\n\n{}",
        "x\n\n".repeat(30),
        "y\n\n".repeat(30)
    ));
    r.draw();
    assert!(!r.draw().join("\n").contains("foxtrot"));
    find_via_keys(&mut r, "foxtrot golf");
    let s = r.draw().join("\n");
    assert!(s.contains("foxtrot") && !s.contains("foxtrot golf"), "found across the wrap: {s}");
}

#[test]
fn ctrl_f_sets_the_draft_aside_and_every_way_out_gives_it_back() {
    let mut r = Rig::new(80, 24);
    long_talk(&mut r);
    let ctrl_f = |r: &mut Rig| r.app.input(Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)));
    for way in 0..3 {
        r.kind("my draft");
        ctrl_f(&mut r);
        assert_eq!(r.app.composer.text, ":find ");
        match way {
            0 => {
                r.kind("marker");
                r.press(KeyCode::Enter);
            }
            1 => r.press(KeyCode::Esc),
            _ => r.app.input(Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))),
        }
        assert_eq!(r.app.composer.text, "my draft", "way {way}");
        r.app.composer.take();
    }
    ctrl_f(&mut r);
    ctrl_f(&mut r);
    assert_eq!(r.app.composer.text, ":find ", "a second ctrl+f changes nothing");
    r.press(KeyCode::Enter);
    r.draw();
    assert!(r.app.selection.is_some(), "ctrl+f then enter repeats the last search");
}

#[test]
fn closing_a_search_while_working_does_not_stop_the_agent() {
    let mut r = Rig::new(80, 24);
    r.press(KeyCode::Char('a'));
    r.press(KeyCode::Enter);
    while r.sent.try_recv().is_ok() {}
    r.app.state = State::Working;
    r.app.input(Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)));
    r.press(KeyCode::Esc);
    r.app.input(Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)));
    r.app.input(Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
    assert!(r.sent.try_recv().is_err(), "no Cancel was sent");
    assert!(r.app.state == State::Working);
}

#[test]
fn ctrl_f_does_nothing_while_something_is_asked() {
    let mut r = Rig::new(80, 24);
    r.kind("draft");
    let _answer = r.ask("ls");
    r.app.input(Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)));
    assert!(r.app.searching.is_none());
    assert_eq!(r.app.composer.text, "draft");
}

#[test]
fn a_question_closes_a_search_so_enter_cannot_answer_with_find() {
    let mut r = Rig::new(80, 24);
    r.kind("draft");
    r.app.input(Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)));
    let (tx, answer) = std::sync::mpsc::channel();
    r.app.agent_event(FromAgent::Question {
        message: "Which?".into(),
        schema: json!({"properties": {"q": {"type": "string", "title": "Which?"}}}),
        reply: Box::new(move |a| tx.send(a).unwrap()),
    });
    assert!(r.app.searching.is_none());
    assert_eq!(r.app.composer.text, "", "the question starts empty");
    std::thread::sleep(Duration::from_millis(550));
    r.kind("blue");
    r.press(KeyCode::Enter);
    assert_eq!(serde_json::to_value(answer.try_recv().unwrap()).unwrap(), json!({"q": "blue"}));
    assert_eq!(r.app.composer.text, "draft");
}

#[test]
fn an_approval_closes_a_search() {
    let mut r = Rig::new(80, 24);
    r.kind("draft");
    r.app.input(Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)));
    let _answer = r.ask("ls");
    assert!(r.app.searching.is_none());
    assert_eq!(r.app.composer.text, "draft");
}

#[test]
fn find_sees_text_that_has_not_been_drawn_yet() {
    let mut r = Rig::new(80, 24);
    r.draw();
    r.say("just streamed");
    r.kind(":find streamed");
    r.press(KeyCode::Enter);
    assert!(r.app.selection.is_some());
}

#[test]
fn no_match_leaves_the_view_alone_and_says_so() {
    let mut r = Rig::new(80, 24);
    long_talk(&mut r);
    r.press(KeyCode::PageUp);
    r.draw();
    let top = r.app.top;
    find_via_keys(&mut r, "zebra");
    assert_eq!(r.app.top, top);
    assert!(r.draw().last().unwrap().contains("No match for zebra"));
    r.app.find.clear();
    find_via_keys(&mut r, "");
    assert!(r.draw().last().unwrap().contains("Type :find and what to look for"));
}

#[tokio::test(flavor = "multi_thread")]
async fn context_goes_once_as_its_own_block() {
    let mut l = Live::start(None);
    // The mock reads the first block's first word as its script.
    l.rig.app.context = Some("blocks of notes\u{1b}]0;OWNED\u{7}".into());
    l.see("Auto").await;
    l.see("context from your config").await;
    l.prompt("hello");
    let screen = l.see("got text text: blocks of notes").await;
    assert!(!screen.contains("OWNED") && !screen.contains('\u{1b}'), "{screen}");
    l.see("ready").await;
    l.prompt("blocks again");
    l.see("got text: blocks again").await;
}

/// Two windows in one project, with `claude` in a git repository of its own.
fn pair() -> (tempfile::TempDir, Rig, Rig) {
    let room = tempfile::tempdir().unwrap();
    let path = room.path().join("booth.db");
    let (mut a, mut b) = (Rig::new(80, 40), Rig::new(80, 40));
    on_bus(&mut a, &path, "claude");
    on_bus(&mut b, &path, "gemini");
    let repo = room.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    assert!(Command::new("git").args(["init", "-q"]).current_dir(&repo).status().unwrap().success());
    a.app.cwd = repo;
    (room, a, b)
}

impl Rig {
    fn run(&mut self, line: &str) {
        self.kind(line);
        self.press(KeyCode::Enter);
    }
    fn mail(&mut self) -> String {
        self.app.bus.as_mut().unwrap().read(None).unwrap()
    }
    /// Tick until the handoff, which waits for git, is on its way.
    fn delivered(&mut self) {
        let start = Instant::now();
        while self.app.handoff.is_some() {
            assert!(start.elapsed() < Duration::from_secs(10), "never sent");
            std::thread::sleep(Duration::from_millis(10));
            self.app.tick();
        }
    }
}

#[test]
fn handoff_sends_the_agents_summary_and_shows_it() {
    let (_room, mut a, mut b) = pair();
    a.run(":handoff gemini");
    assert!(a.prompted().contains("handoff"));
    assert!(!b.mail().contains("task"), "nothing goes before the summary");
    a.say("Goal: ship it\u{1b}]52;c;b3duZWQ=\u{7}");
    a.app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
    let mail = b.mail();
    assert!(mail.contains("from claude to gemini · task") && mail.contains("Goal: ship it"), "{mail}");
    assert!(!mail.contains('\u{1b}'));
    assert!(a.draw().join("\n").contains("Handoff sent to gemini"));
}

#[test]
fn an_agent_that_cannot_answer_still_hands_off_within_the_limit() {
    let (_room, mut a, mut b) = pair();
    std::fs::write(a.app.cwd.join("evil\u{1b}[2J\nname.rs"), "").unwrap();
    a.run("fix the parser");
    a.app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
    a.app.input(Event::Paste("é".repeat(20_000)));
    a.press(KeyCode::Enter);
    a.app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
    a.run(":handoff gemini");
    a.app.agent_event(FromAgent::Turn(Err("usage limit reached".into())));
    a.delivered();
    let mail = b.mail();
    for part in ["session id: claude", "name.rs", "fix the parser", "[cut"] {
        assert!(mail.contains(part), "{part} is missing in\n{mail}");
    }
    assert!(mail.len() < 17 * 1024 && !mail.contains('\u{1b}') && !mail.contains("Write a handoff"), "{mail}");

    a.app.agent_event(FromAgent::Exited(None));
    a.run(":handoff gemini");
    a.delivered();
    assert!(b.mail().contains("fix the parser"), "a stopped agent can still be handed off");
}

#[test]
fn a_long_summary_is_cut_and_says_so() {
    let (_room, mut a, mut b) = pair();
    a.run(":handoff gemini");
    a.say(&"漢".repeat(10_000));
    a.app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
    assert!(b.mail().contains("[cut"));
    assert!(a.draw().join("\n").contains("[cut"));
}

#[test]
fn handoff_sends_nothing_when_stopped_or_aimed_at_nobody() {
    let (_room, mut a, mut b) = pair();
    a.run(":handoff nobody");
    assert!(a.draw().join("\n").contains("booth claude --name nobody"));
    a.run(":handoff x;rm");
    a.run(":handoff claude");
    assert!(a.sent.try_recv().is_err());
    a.run(":handoff gemini");
    a.press(KeyCode::Esc);
    a.say("half a summary");
    a.app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
    a.app.agent_event(FromAgent::Exited(None));
    a.app.tick();
    assert!(a.app.handoff.is_none() && !b.mail().contains("task"));
}

#[test]
fn searching_covers_the_window_without_answering_the_agent() {
    use crate::picker::tests::{fake, hit};
    let room = tempfile::tempdir().unwrap();
    let mut r = Rig::new(80, 24);
    r.app.history = Some((room.path().join("search.db"), room.path().into()));
    r.kind(":search old words");
    r.press(KeyCode::Enter);
    let screen = r.draw().join("\n");
    assert!(screen.contains("Find a session") && screen.contains("old words"), "{screen}");

    let (mut picker, _asks) = fake("");
    picker.found(vec![hit("mock", "s1", "This one", room.path()), hit("claude", "s1", "Other", room.path())]);
    r.app.picker = Some(picker);
    let answer = r.ask("ls");
    std::thread::sleep(Duration::from_millis(550));
    assert!(r.draw().last().unwrap().contains("needs an answer"));
    r.press(KeyCode::Char('1'));
    r.press(KeyCode::Backspace);
    assert!(answer.try_recv().is_err(), "the key was for the search box");
    r.app
        .picker
        .as_mut()
        .unwrap()
        .found(vec![hit("mock", "s1", "This one", room.path()), hit("claude", "s1", "Other", room.path())]);
    r.press(KeyCode::Enter);
    assert!(r.app.switch.is_none(), "it's the session already on the screen");
    r.press(KeyCode::Down);
    r.press(KeyCode::Enter);
    assert_eq!(r.app.switch.as_ref().unwrap().agent, "claude");
    r.press(KeyCode::Esc);
    assert!(r.draw().join("\n").contains("Allow? Run it"));
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_a_session_ends_its_agent_before_another_starts() {
    let room = tempfile::tempdir().unwrap();
    let store = room.path().join("booth.db");
    let mut l = Live::start(None);
    l.rig.app.use_bus(Ok(Bus::join(&store, "/p".into(), "mock", None, None).unwrap()));
    l.see("Auto").await;
    l.prompt("ask");
    l.see("rm -rf ./build").await;
    let id = l.rig.app.session.clone().unwrap();
    // The mock's session id holds its process id.
    let pid = id.strip_prefix("mock-").unwrap().to_owned();
    let running = || Command::new("kill").args(["-0", &pid]).output().unwrap().status.success();
    assert!(running() && Bus::is_open(&store, "mock", &id).unwrap());
    let resume = crate::close(l.rig.app, l.agent).await;
    assert_eq!(resume, Some(format!("cd -- / && booth mock --resume {id}")));
    assert!(!running() && !Bus::is_open(&store, "mock", &id).unwrap());
}

/// One window with both, `b` hidden, and where to send events as each agent.
fn together(a: App, b: App) -> (Agents, UnboundedReceiver<Tagged>, [UnboundedSender<FromAgent>; 2]) {
    let ((a_tx, a_rx), (b_tx, b_rx)) = (unbounded_channel(), unbounded_channel());
    let (mut agents, events) = Agents::new(a, a_rx, tokio::spawn(async {}));
    agents.add(b, b_rx, tokio::spawn(async {}));
    (agents, events, [a_tx, b_tx])
}

fn draw(app: &mut App) -> String {
    let mut screen = Terminal::new(TestBackend::new(80, 24)).unwrap();
    screen.draw(|f| app.draw(f)).unwrap();
    screen.backend().buffer().content.iter().map(|c| c.symbol()).collect()
}

fn chunk(text: &str) -> FromAgent {
    let u = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}});
    FromAgent::Update(Box::new(serde_json::from_value(u).unwrap()))
}

fn permission() -> (FromAgent, std::sync::mpsc::Receiver<Option<String>>) {
    let (tx, answer) = std::sync::mpsc::channel();
    let request = serde_json::from_value(json!({"sessionId": "s1", "toolCall": {"toolCallId": "t", "title": "Run it"},
        "options": [{"optionId": "y", "name": "Yes", "kind": "allow_once"}]}));
    (FromAgent::Permission(Box::new(request.unwrap()), Box::new(move |o| tx.send(o).unwrap())), answer)
}

#[tokio::test]
async fn a_hidden_agent_changes_only_its_own_transcript_and_gets_no_input() {
    let (a, mut b) = (Rig::new(80, 24), Rig::new(80, 24));
    let (mut agents, mut events, [a_tx, b_tx]) = together(a.app, b.app);
    let before = draw(agents.shown());
    b_tx.send(chunk("from the hidden one")).unwrap();
    assert!(!agents.event(events.recv().await.unwrap()), "nothing to draw");
    assert_eq!(draw(agents.shown()), before);
    assert!(draw(&mut agents.list[1].app).contains("from the hidden one"));
    a_tx.send(chunk("from the shown one")).unwrap();
    assert!(agents.event(events.recv().await.unwrap()));
    assert!(draw(agents.shown()).contains("from the shown one"));
    assert!(!draw(&mut agents.list[1].app).contains("from the shown one"));

    agents.input(Event::FocusLost);
    assert_eq!(agents.window_title(), "mock");
    let (ask, answer) = permission();
    b_tx.send(ask).unwrap();
    agents.event(events.recv().await.unwrap());
    assert_eq!(agents.window_title(), "(1) mock");
    assert_eq!(agents.list[1].app.notify, ["mock needs you"]);
    std::thread::sleep(Duration::from_millis(550));
    agents.input(Event::Key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE)));
    agents.input(Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    assert!(answer.try_recv().is_err(), "the keys were for the agent on screen");
    assert!(b.sent.try_recv().is_err());
    agents.show(1);
    assert_eq!(agents.window_title(), "● mock", "it no longer counts as hidden");
}

#[tokio::test]
async fn an_event_from_a_closed_agent_reaches_no_other() {
    let (a, b) = (Rig::new(80, 24), Rig::new(80, 24));
    let (mut agents, mut events, [a_tx, b_tx]) = together(a.app, b.app);
    agents.list.remove(0);
    let (_c_tx, c_rx) = unbounded_channel();
    agents.add(Rig::new(80, 24).app, c_rx, tokio::spawn(async {}));
    let (ask, answer) = permission();
    a_tx.send(ask).unwrap();
    assert!(!agents.event(events.recv().await.unwrap()));
    assert!(agents.apps().all(|app| !app.needs_you()));
    assert!(answer.try_recv().is_err(), "nobody allowed it");
    b_tx.send(chunk("still mine")).unwrap();
    assert!(agents.event(events.recv().await.unwrap()), "b has moved to the first place");
    assert!(draw(agents.shown()).contains("still mine") && !draw(&mut agents.list[1].app).contains("still mine"));
}

#[tokio::test]
async fn one_tick_checks_in_every_agent_and_wakes_only_the_one_with_mail() {
    let (room, mut a, mut b) = pair();
    a.app.bus.as_mut().unwrap().send("gemini", "task", "SECRET PLAN", None).unwrap();
    let (mut agents, _events, _senders) = together(a.app, b.app);
    let (ask, _answer) = permission();
    agents.shown().agent_event(ask);
    let path = room.path().join("booth.db");
    let open = |agent: &str| Bus::is_open(&path, agent, agent).unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute("UPDATE sessions SET seen = 0", []).unwrap();
    std::thread::sleep(Duration::from_millis(2050));
    agents.tick();
    assert!(open("claude") && open("gemini"));
    assert!(a.sent.try_recv().is_err());
    let Ok(ToAgent::Prompt(woken)) = b.sent.try_recv() else { panic!("gemini has mail") };
    let woken = serde_json::to_string(&woken).unwrap();
    assert!(woken.contains("message from claude") && !woken.contains("SECRET"), "{woken}");
    let screen = draw(&mut agents.list[1].app);
    assert!(screen.contains("● claude (p) needs you: Run it") && !screen.contains("● gemini"), "{screen}");

    db.execute("UPDATE sessions SET seen = 0", []).unwrap();
    while_away(agents.apps(), || {
        let start = Instant::now();
        while !(open("claude") && open("gemini")) {
            assert!(start.elapsed() < Duration::from_secs(5), "an editor made an agent look closed");
            std::thread::sleep(Duration::from_millis(20));
        }
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn two_real_agents_share_a_window_and_both_end_with_it() {
    let (a, b) = (Live::start(None), Live::start(None));
    let (mut agents, mut events) = Agents::new(a.rig.app, a.events, a.agent);
    agents.add(b.rig.app, b.events, b.agent);
    let type_in = |agents: &mut Agents, text: &str| {
        text.chars().for_each(|c| agents.input(Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))));
        agents.input(Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    };
    type_in(&mut agents, "hang");
    agents.show(1);
    std::thread::sleep(Duration::from_millis(550));
    type_in(&mut agents, "ask");
    agents.show(0);
    let both = async {
        while !(draw(&mut agents.list[0].app).contains("working on it") && agents.list[1].app.needs_you()) {
            let event = events.recv().await.unwrap();
            agents.event(event);
        }
    };
    tokio::time::timeout(Duration::from_secs(10), both).await.unwrap();
    assert!(!agents.list[0].app.needs_you() && !draw(&mut agents.list[1].app).contains("working on it"));
    let mut ids: Vec<String> = agents.apps().map(|app| app.session.clone().unwrap()).collect();
    assert_ne!(ids[0], ids[1]);
    let mut c = Live::start(None);
    c.see("Auto").await;
    let closed = c.rig.app.session.clone().unwrap();
    let id = agents.add(c.rig.app, c.events, c.agent);
    agents.show(id);
    assert!(agents.close_shown());
    let resume: Vec<_> = ids.iter().map(|id| format!("cd -- / && booth mock --resume {id}")).collect();
    assert_eq!(agents.close().await, resume);
    ids.push(closed);
    for id in ids {
        let pid = id.strip_prefix("mock-").unwrap();
        assert!(!Command::new("kill").args(["-0", pid]).output().unwrap().status.success(), "{id} still runs");
    }
}

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn screen(agents: &mut Agents, width: u16) -> Vec<String> {
    let mut screen = Terminal::new(TestBackend::new(width, 24)).unwrap();
    screen.draw(|f| agents.draw(f)).unwrap();
    let cells = &screen.backend().buffer().content;
    cells.chunks(width.into()).map(|row| row.iter().map(|c| c.symbol()).collect()).collect()
}

fn click_at(agents: &mut Agents, (column, row): (u16, u16)) {
    for kind in [MouseEventKind::Down(MouseButton::Left), MouseEventKind::Up(MouseButton::Left)] {
        agents.input(Event::Mouse(MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }));
    }
}

/// Every way an agent can come on screen.
const REVEAL: [fn(&mut Agents); 3] = [
    |agents| agents.show(1),
    |agents| assert!(agents.close_shown()),
    // Showing what is on screen already, as coming back from a list does.
    |agents| {
        agents.show(1);
        std::thread::sleep(Duration::from_millis(550));
        agents.show(1);
    },
];

#[tokio::test]
async fn switching_to_an_approval_never_answers_it_at_once() {
    for (way, reveal) in REVEAL.into_iter().enumerate() {
        for click in [false, true] {
            let (a, b) = (Rig::new(80, 24), Rig::new(80, 24));
            let (mut agents, mut events, [_, b_tx]) = together(a.app, b.app);
            let (ask, answer) = permission();
            b_tx.send(ask).unwrap();
            assert!(agents.event(events.recv().await.unwrap()), "the status line says so");
            // An option was highlighted, and buttons drawn, when it was last on screen.
            agents.show(1);
            std::thread::sleep(Duration::from_millis(550));
            agents.input(key(KeyCode::Down));
            let yes = find(&screen(&mut agents, 80), "1. Yes");
            agents.show(0);
            std::thread::sleep(Duration::from_millis(550));

            reveal(&mut agents);
            if click {
                click_at(&mut agents, yes);
                assert_eq!(find(&screen(&mut agents, 80), "1. Yes"), yes);
                click_at(&mut agents, yes);
            } else {
                agents.input(key(KeyCode::Enter));
                agents.input(key(KeyCode::Char('1')));
            }
            assert!(answer.try_recv().is_err(), "way {way}, click {click}");
            std::thread::sleep(Duration::from_millis(550));
            if click {
                click_at(&mut agents, yes)
            } else {
                agents.input(key(KeyCode::Enter))
            }
            assert_eq!(answer.try_recv().unwrap().as_deref(), Some("y"), "way {way}, click {click}");
        }
    }
}

#[tokio::test]
async fn switching_to_a_plan_never_approves_it_at_once() {
    for click in [false, true] {
        let (a, mut b) = (Rig::new(80, 24), Rig::new(80, 24));
        b.app.open_review(Origin::File, "your plan".into(), "# Plan".into());
        let (mut agents, _events, _senders) = together(a.app, b.app);
        agents.show(1);
        std::thread::sleep(Duration::from_millis(550));
        let approve = find(&screen(&mut agents, 80), "a approve");
        let press = |agents: &mut Agents| {
            if click { click_at(agents, approve) } else { agents.input(key(KeyCode::Char('a'))) }
        };
        press(&mut agents);
        agents.show(0);
        agents.show(1);
        screen(&mut agents, 80);
        press(&mut agents);
        press(&mut agents);
        assert!(b.sent.try_recv().is_err(), "click {click}");
        std::thread::sleep(Duration::from_millis(550));
        press(&mut agents);
        assert!(b.sent.try_recv().is_err(), "the first press before the switch no longer counts");
        press(&mut agents);
        assert!(matches!(b.sent.try_recv(), Ok(ToAgent::Prompt(_))));
    }
}

#[tokio::test]
async fn the_status_line_says_who_waits_behind_the_agent_on_screen() {
    let (_room, a, b) = pair();
    let (mut agents, _events, _senders) = together(a.app, b.app);
    let last = |agents: &mut Agents, width| screen(agents, width).join("\n");
    assert!(!last(&mut agents, 80).contains("←"));
    agents.list[1].app.agent_event(permission().0);
    assert!(last(&mut agents, 80).contains("gemini needs you · ← "));
    agents.input(key(KeyCode::Char('x')));
    agents.input(key(KeyCode::Enter));
    assert!(last(&mut agents, 80).contains("gemini needs you · ← · working 0s"));
    assert!(last(&mut agents, 30).contains("gemini needs you · ← "), "the name isn't cut off");
    let (_tx, rx) = unbounded_channel();
    let mut c = Rig::new(80, 24);
    c.app.agent_event(permission().0);
    agents.add(c.app, rx, tokio::spawn(async {}));
    assert!(last(&mut agents, 80).contains("gemini and 1 more need you · ←"));
    agents.show(1);
    assert!(last(&mut agents, 80).contains("mock needs you · ← · needs you"));
}

#[tokio::test]
async fn leaving_asks_once_and_names_whose_work_would_be_lost() {
    let (_room, a, mut b) = pair();
    b.working();
    let (mut agents, _events, _senders) = together(a.app, b.app);
    for what in [Losing::Quit, Losing::Reload] {
        assert!(!agents.agreed(what));
        assert!(screen(&mut agents, 90).join("\n").contains("gemini: The agent is still working."));
        assert!(agents.agreed(what), "asked only once");
        assert!(!agents.agreed(what), "an answer counts once");
    }
    assert!(agents.agreed(Losing::Close), "only the one on screen would go");
    assert!(!agents.agreed(Losing::Quit));
    agents.shown().composer.set("draft".into());
    assert!(!agents.agreed(Losing::Quit), "that wasn't in the question");
    let line = screen(&mut agents, 100).join("\n");
    assert!(line.contains("Unfinished work in claude, gemini. Quit again to drop it"), "{line}");
    assert!(agents.agreed(Losing::Quit));

    assert!(!agents.agreed(Losing::Close));
    agents.show(1);
    assert!(!agents.agreed(Losing::Close), "agreeing covers one agent");
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_shows_the_next_agent_at_once_and_says_how_to_return() {
    let (room, a, b) = pair();
    let ((a_tx, a_rx), (_b_tx, b_rx)) = (unbounded_channel(), unbounded_channel());
    // An agent that ignores being told to stop.
    let stuck = tokio::spawn(async move {
        let _events = a_tx;
        std::future::pending().await
    });
    let (mut agents, _events) = Agents::new(a.app, a_rx, stuck);
    agents.add(b.app, b_rx, tokio::spawn(async {}));
    let start = Instant::now();
    assert!(agents.close_shown());
    assert!(start.elapsed() < Duration::from_secs(1), "the window froze");
    let seen = screen(&mut agents, 80).join("\n");
    let flat = seen.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("Closed claude. To pick up again: cd -- /"), "{seen}");
    assert!(flat.contains("/repo && booth mock --resume claude"), "{seen}");
    assert_eq!((agents.list.len(), agents.shown().name()), (1, "gemini"));
    let open = |id: &str| Bus::is_open(&room.path().join("booth.db"), id, id).unwrap();
    assert!(open("claude"), "it hasn't exited");
    assert!(agents.refusal("mock", "claude").unwrap().contains("still closing"));
    assert!(!agents.close_shown(), "the last one closes with the window");
    let later = async {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(open("claude"), "still not");
    };
    assert_eq!(tokio::join!(agents.close(), later).0, ["cd -- / && booth mock --resume gemini"]);
    assert!(start.elapsed() >= Duration::from_secs(2), "quitting waits for it too");
    assert!(!open("claude") && !open("gemini"));
}

#[tokio::test(flavor = "multi_thread")]
async fn quitting_closes_every_session_at_once_and_only_after_the_last_agent_exits() {
    let room = tempfile::tempdir().unwrap();
    let path = room.path().join("booth.db");
    let rig = |i: usize| {
        let mut r = Rig::new(80, 24);
        on_bus(&mut r, &path, &format!("a{i}"));
        r.app
    };
    let (exit, exits) = tokio::sync::oneshot::channel::<()>();
    let slow = tokio::spawn(async move { _ = exits.await });
    let (mut agents, _events) = Agents::new(rig(0), unbounded_channel().1, slow);
    for i in 1..30 {
        agents.add(rig(i), unbounded_channel().1, tokio::spawn(async {}));
    }
    let db = rusqlite::Connection::open(&path).unwrap();
    let open =
        move || db.query_row("SELECT count(*) FROM sessions WHERE seen > 0", [], |r| r.get::<_, i64>(0)).unwrap();
    let seen = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(open(), 30, "one still runs");
        exit.send(()).unwrap();
        loop {
            match open() {
                30 => {}
                fewer => break fewer,
            }
        }
    });
    assert_eq!(agents.close().await.len(), 30);
    assert_eq!(seen.join().unwrap(), 0, "closed one by one");
}

#[tokio::test]
async fn resuming_replaces_one_agent_and_leaves_the_rest_alone() {
    let (_room, a, mut b) = pair();
    b.working();
    let (mut agents, _events, _senders) = together(a.app, b.app);
    let add = |agents: &mut Agents, id: &str| {
        let mut c = Rig::new(80, 24);
        c.app.session = Some(id.into());
        agents.add(c.app, unbounded_channel().1, tokio::spawn(async {}))
    };
    assert!(agents.refusal("mock", "gemini").unwrap().contains("as gemini"), "a hidden one counts");
    assert_eq!(agents.refusal("claude", "gemini"), None, "another kind of agent");
    let new = add(&mut agents, "new");
    agents.replace(0, new);
    let ids = |agents: &Agents| agents.list.iter().map(|r| r.app.session.clone().unwrap()).collect::<Vec<_>>();
    assert_eq!((ids(&agents), agents.shown_id()), (vec!["new".into(), "gemini".into()], new));
    assert!(agents.list[1].app.unfinished().is_some());

    // The user went elsewhere before it opened.
    agents.show(1);
    let newer = add(&mut agents, "newer");
    agents.replace(new, newer);
    assert_eq!((ids(&agents), agents.shown_id()), (vec!["newer".into(), "gemini".into()], 1));
    // Or closed the one it was for.
    let last = add(&mut agents, "last");
    agents.replace(new, last);
    assert_eq!((agents.list.len(), agents.shown_id()), (3, last));
}

#[tokio::test]
async fn work_that_came_after_a_session_was_picked_keeps_the_agent_open() {
    use crate::picker::tests::{fake, hit};
    type Happens = fn(&mut App);
    let later: [(Happens, bool, usize); 6] = [
        (|_| (), false, 2),
        // Woken by mail, and done already.
        (
            |app| {
                app.news.ring = vec!["gemini".into()];
                app.ring();
                app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
            },
            true,
            2,
        ),
        (
            |app| {
                app.picker = None;
                app.composer.set("and another thing".into());
            },
            true,
            0,
        ),
        (
            |app| {
                app.picker = None;
                app.open_review(Origin::Other, "it".into(), "it".into());
                "chm".chars().for_each(|c| app.input(key(KeyCode::Char(c))));
            },
            true,
            0,
        ),
        // The work the user agreed to drop goes on.
        (|app| app.agent_event(chunk("more")), false, 2),
        (|app| app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn))), false, 2),
    ];
    for (way, (happens, both, shown)) in later.into_iter().enumerate() {
        let (room, mut a, b) = pair();
        if way > 3 {
            a.working();
        }
        let (mut picker, _asks) = fake("");
        picker.found(vec![hit("claude", "old", "Old", Path::new("/"))]);
        a.app.picker = Some(picker);
        a.press(KeyCode::Enter);
        if way > 3 {
            a.press(KeyCode::Enter);
        }
        assert!(a.app.switch.take().is_some(), "way {way}");
        let (mut agents, _events, _senders) = together(a.app, b.app);
        happens(agents.shown());
        let mut c = Rig::new(80, 24);
        // As the store would name it, with the other still open.
        let store = room.path().join("booth.db");
        c.app.use_bus(Ok(Bus::join(&store, "/p".into(), "claude", None, Some("old")).unwrap()));
        assert_eq!(c.app.name(), "claude-2");
        let new = agents.add(c.app, unbounded_channel().1, tokio::spawn(async {}));
        agents.replace(0, new);
        assert_eq!((agents.list.len() == 3, agents.shown_id()), (both, shown), "way {way}");
        let names: Vec<_> = agents.list.iter().map(|r| r.app.name().to_owned()).collect();
        if both {
            assert_eq!(names, ["claude", "gemini", "claude-2"], "nobody is renamed");
            assert!(agents.get(0).picker.is_none());
            assert_eq!(agents.shown().toast(), Some("claude has new work, so both stay open · ctrl+t shows all"));
        } else {
            assert_eq!(names, ["claude", "gemini"]);
        }
    }
}

#[test]
fn new_and_close_are_offered_and_only_ask_the_window() {
    let mut r = Rig::new(100, 40);
    r.app.kinds = ["claude", "mock", "x\u{1b}[2J"].map(Into::into).to_vec();
    let asked = |r: &mut Rig| r.app.new.take().map(|l| (l.agent, l.name));
    r.kind(":new");
    let names = |r: &Rig| r.app.completions().into_iter().map(|(n, _)| n).collect::<Vec<_>>();
    assert_eq!(names(&r), [":new", ":new mock", ":new claude", ":new x"]);
    r.press(KeyCode::Enter);
    assert_eq!(asked(&mut r), Some(("mock".into(), None)), "the same kind");
    r.kind(":new cl");
    r.press(KeyCode::Enter);
    assert_eq!(asked(&mut r), Some(("claude".into(), None)));
    let longest = "a".repeat(64);
    r.run(&format!(":new gemini {longest}"));
    assert_eq!(asked(&mut r), Some(("gemini".into(), Some(longest))));
    r.run(":new gemini  reviewer");
    assert_eq!(asked(&mut r), Some(("gemini".into(), Some("reviewer".into()))));
    r.kind(":new gemini rev");
    assert!(names(&r).is_empty(), "nothing in the way of a name");
    r.press(KeyCode::Enter);
    assert_eq!(asked(&mut r), Some(("gemini".into(), Some("rev".into()))));
    let rules = "Couldn't do that: names are 1 to 64 lowercase letters, digits or dashes";
    for (line, why) in [
        (":new mock Reviewer", rules),
        (":new mock \u{1b}]0;OWNED\u{7}", rules),
        (&format!(":new mock {}", "a".repeat(65)), rules),
        (":new mock reviewer too", "Use :new, an agent or a model, and at most one name"),
        (":new rm -rf /", "Use :new, an agent or a model, and at most one name"),
    ] {
        r.run(line);
        assert_eq!((asked(&mut r), r.app.toast()), (None, Some(why)), "{line:?}");
    }
    r.run(":new /bin/rm");
    let (typed, _) = asked(&mut r).unwrap();
    assert!(config::agent(&typed).is_err(), "what is typed is a name to look up, never a command");
    r.run(":close");
    assert!(std::mem::take(&mut r.app.close));
    r.run(":help");
    let help = r.draw().join("\n");
    assert!(help.contains(":new claude · :new mock · :new x") && help.contains(":close stops"), "{help}");
    r.app.refused("no\u{1b}]0;OWNED\u{7} such agent");
    assert!(r.draw().join("\n").contains("no such agent"));
}

#[test]
fn a_model_can_be_named_wherever_an_agent_can() {
    let mut r = Rig::new(100, 40);
    r.app.kinds = ["claude", "gemini", "opus"].map(Into::into).to_vec();
    r.app.models = crate::models::tests::models(&[
        ("claude", "opus", "Opus"),
        ("claude", "sonnet[1m]", "Sonnet 1M"),
        ("claude", "sonnet", "Sonnet"),
        ("gemini", "gemini 3 (High)", "Gemini 3 (High)"),
        ("gemini", "neon", "Neon"),
        ("claude", "n2", "Neon"),
        ("claude", "$(touch ran)", "Odd"),
    ])
    .list;
    let mut asked = |line: &str| {
        r.run(line);
        r.app.new.take().map(|l| (l.agent, l.model.unwrap_or_default(), l.name.unwrap_or_default()))
    };
    let is = |a: &str, m: &str, n: &str| Some((a.to_owned(), m.to_owned(), n.to_owned()));
    assert_eq!(asked(":new opus"), is("opus", "", ""), "an agent's name wins");
    assert_eq!(asked(":new gemini 3"), is("gemini", "", "3"), "as before there were models");
    assert_eq!(asked(":new claude/opus critic"), is("claude", "opus", "critic"));
    assert_eq!(asked(":new sonnet"), is("claude", "sonnet", ""), "enter takes the one typed in full");
    assert_eq!(asked(":new gemini 3 (high)"), is("gemini", "gemini 3 (High)", ""));
    assert_eq!(asked(":new Gemini 3 (High) critic"), is("gemini", "gemini 3 (High)", "critic"));
    assert_eq!(asked(":new $(touch ran)"), is("claude", "$(touch ran)", ""), "only passed on");
    assert_eq!(asked(":new sonnet a b"), None);
    assert_eq!(asked(":new sonnet \u{1b}[2J"), None);
    r.app.completion = 0;
    r.app.composer.set(":new Neon critic".into());
    r.press(KeyCode::Enter);
    assert!(r.app.new.is_none() && r.draw().join("\n").contains("Choose one: gemini/neon · claude/n2"));
    r.kind(":n");
    assert!(!r.draw().join("\n").contains("sonnet"));
    r.kind("ew son");
    assert!(r.draw().join("\n").contains(":new sonnet  Sonnet · claude"));
}

/// With the mock as the program, given some arguments, and started on a model.
fn open_on(model: &str, args: &[&str], room: &Path) -> Live {
    let mock = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().join("examples/mock_agent");
    let command = [mock.to_str().unwrap()].iter().chain(args).map(|a| a.to_string()).collect();
    let config = config::AgentConfig { command, mode: Some("auto".into()), ask_mode: None };
    let launch = Launch {
        agent: "mock".into(),
        resume: None,
        name: Some("critic".into()),
        model: Some(model.into()),
        folder: room.into(),
    };
    let mut rig = Rig::new(100, 40);
    let (app, events, agent) = crate::start(launch.prepare(config, &room.join("booth.db")).unwrap(), None);
    rig.app = app;
    Live { rig, events, agent }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_session_is_on_its_model_before_the_first_prompt() {
    let room = tempfile::tempdir().unwrap();
    let mut l = open_on("opus", &["models=default,opus"], room.path());
    // Sent while it starts, so it goes out at once.
    l.prompt("which");
    l.see("this is opus").await;
    l.see("Auto").await;
    assert_eq!(l.rig.app.launch().model, None, "there's a session to resume now");
    crate::close(l.rig.app, l.agent).await;

    let mut l = open_on("opus", &["models=default,opus"], room.path());
    l.see("Auto").await;
    let again = l.rig.app.launch();
    assert_eq!((again.model.as_deref(), again.name.as_deref()), (Some("opus"), Some("critic")), "for a reload");
    let odd = json!([{"id": "model", "name": "Model", "category": "model", "type": "select",
        "currentValue": "x\u{0}@/etc", "options": []}]);
    l.rig.app.agent_event(FromAgent::Options(serde_json::from_value(odd).unwrap()));
    assert_eq!(l.rig.app.launch().model, None, "this could not be passed on");
    crate::close(l.rig.app, l.agent).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_refuses_the_model_says_so_and_keeps_its_own() {
    let room = tempfile::tempdir().unwrap();
    for (model, args, why) in [
        (
            "opus",
            &["models=default,opus", "stubborn"][..],
            "It refused opus, so it uses its default model. not on your plan",
        ),
        ("o\u{1b}[2Jther", &["models=default,opus"], "It doesn't offer other here, so it uses its default model."),
        ("opus", &[], "It sent no models, so it isn't using opus."),
    ] {
        let mut l = open_on(model, args, room.path());
        l.see(why).await;
        l.see("Auto").await;
        l.prompt("which");
        l.see("this is default").await;
        crate::close(l.rig.app, l.agent).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_in_one_window_each_start_in_their_own_folder() {
    let room = tempfile::tempdir().unwrap();
    let folder = room.path().canonicalize().unwrap();
    let config = config::AgentConfig {
        command: vec!["/bin/sh".into(), "-c".into(), "pwd > here".into()],
        mode: None,
        ask_mode: None,
    };
    let (_commands, rx) = unbounded_channel();
    crate::agent::run(config, folder.clone(), None, None, None, rx, unbounded_channel().0).await;
    assert_eq!(std::fs::read_to_string(folder.join("here")).unwrap().trim(), folder.to_str().unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_window_with_thirty_agents_stays_quick() {
    let room = tempfile::tempdir().unwrap();
    let path = room.path().join("booth.db");
    let rig = |i: usize| {
        let mut r = Rig::new(80, 24);
        on_bus(&mut r, &path, &format!("a{i}"));
        r.app
    };
    let (mut agents, _events) = Agents::new(rig(0), unbounded_channel().1, tokio::spawn(async {}));
    for i in 1..30 {
        let id = agents.add(rig(i), unbounded_channel().1, tokio::spawn(std::future::pending()));
        agents.show(id);
    }
    let start = Instant::now();
    agents.tick();
    screen(&mut agents, 80);
    press(&mut agents, KeyCode::Left);
    screen(&mut agents, 80);
    assert!(start.elapsed() < Duration::from_millis(500), "{:?}", start.elapsed());
    let start = Instant::now();
    assert_eq!(agents.close().await.len(), 30);
    assert!(start.elapsed() < Duration::from_secs(6), "they share the time: {:?}", start.elapsed());
}

/// A key pressed on its own, not held down.
fn press(agents: &mut Agents, code: KeyCode) {
    agents.left = None;
    agents.input(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
}

fn delete_and_enter(agents: &mut Agents) {
    press(agents, KeyCode::Delete);
    press(agents, KeyCode::Enter);
}

fn window(agents: &mut Agents) -> String {
    screen(agents, 80).concat()
}

#[tokio::test]
async fn left_on_an_empty_prompt_shows_every_agent_and_keys_stay_in_the_grid() {
    let (a, mut b) = (Rig::new(80, 24), Rig::new(80, 24));
    let (mut agents, _events, _senders) = together(a.app, b.app);
    agents.input(Event::Paste("x".into()));
    press(&mut agents, KeyCode::Left);
    assert!(agents.grid.is_none(), "left moves the cursor in a prompt");
    press(&mut agents, KeyCode::Delete);
    press(&mut agents, KeyCode::Left);
    let title = json!({"sessionUpdate": "session_info_update",
        "title": "\u{1b}]0;OWNED\u{7}\u{1b}[2Jfix\nit\u{202e}"});
    let text = chunk("first\nlast \u{1b}]52;c;b3duZWQ=\u{7}words\u{1b}[31m\n```\n");
    agents.list[1].app.agent_event(FromAgent::Update(Box::new(serde_json::from_value(title).unwrap())));
    agents.list[1].app.agent_event(text);
    let screen = window(&mut agents);
    assert!(screen.contains("mock: fix it · mock") && screen.contains("last words") && screen.contains("+ new agent"));
    for bad in ["OWNED", "\u{1b}", "[2J", "[31m", "b3du", "\u{202e}"] {
        assert!(!screen.contains(bad), "{bad:?} reached the screen");
    }
    agents.input(Event::Paste("typed at the grid".into()));
    press(&mut agents, KeyCode::Char('z'));
    assert_eq!(agents.shown().composer.text, "");
    press(&mut agents, KeyCode::Right);
    press(&mut agents, KeyCode::Enter);
    assert!(agents.grid.is_none() && agents.shown_id() == 1);
    agents.input(Event::Paste("hi".into()));
    std::thread::sleep(Duration::from_millis(550));
    press(&mut agents, KeyCode::Enter);
    assert!(matches!(b.sent.try_recv(), Ok(ToAgent::Prompt(_))));
}

#[tokio::test]
async fn the_grid_opens_over_a_prompt_that_stays_with_its_own_agent() {
    let (mut a, mut b) = (Rig::new(80, 24), Rig::new(80, 24));
    a.image("aGk=");
    a.kind("secret draft");
    let (mut agents, _events, _senders) = together(a.app, b.app);
    let ctrl_t = |agents: &mut Agents| {
        agents.input(Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL)));
    };
    let typed = agents.shown().composer.text.clone();
    // Mid-text, left only moves the cursor.
    press(&mut agents, KeyCode::Left);
    assert!(agents.grid.is_none());
    ctrl_t(&mut agents);
    assert!(agents.grid.is_some());
    press(&mut agents, KeyCode::Right);
    press(&mut agents, KeyCode::Enter);
    assert_eq!((agents.shown_id(), agents.shown().composer.text.as_str()), (1, ""));
    assert!(!window(&mut agents).contains("secret"));
    agents.input(Event::Paste("hi".into()));
    std::thread::sleep(Duration::from_millis(550));
    press(&mut agents, KeyCode::Enter);
    let Ok(ToAgent::Prompt(blocks)) = b.sent.try_recv() else { panic!("nothing sent") };
    assert_eq!(serde_json::to_value(blocks).unwrap(), json!([{"type": "text", "text": "hi"}]));
    ctrl_t(&mut agents);
    press(&mut agents, KeyCode::Left);
    press(&mut agents, KeyCode::Enter);
    assert_eq!((agents.shown_id(), &agents.shown().composer.text), (0, &typed));
    // The cursor is still before the last letter.
    press(&mut agents, KeyCode::Char('_'));
    assert!(agents.shown().composer.text.ends_with("draf_t"));
    press(&mut agents, KeyCode::Home);
    press(&mut agents, KeyCode::Left);
    assert!(agents.grid.is_some(), "left at the start, with text");
    press(&mut agents, KeyCode::Esc);
    std::thread::sleep(Duration::from_millis(550));
    press(&mut agents, KeyCode::Enter);
    let sent = a.sent.try_recv();
    let Ok(ToAgent::Prompt(blocks)) = sent else { panic!("nothing sent") };
    assert!(serde_json::to_string(&blocks).unwrap().contains("aGk="), "the image stayed attached");
}

#[tokio::test]
async fn opening_the_grid_over_an_approval_never_answers_it() {
    let (a, b) = (Rig::new(80, 24), Rig::new(80, 24));
    let (mut agents, _events, _senders) = together(a.app, b.app);
    let (ask, answer) = permission();
    agents.shown().agent_event(ask);
    window(&mut agents);
    std::thread::sleep(Duration::from_millis(550));
    agents.input(Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL)));
    assert!(agents.grid.is_some() && answer.try_recv().is_err());
    press(&mut agents, KeyCode::Esc);
    press(&mut agents, KeyCode::Char('1'));
    assert!(answer.try_recv().is_err(), "the delay starts again");
}

#[tokio::test]
async fn enter_meant_for_one_agent_does_nothing_in_the_next() {
    for (way, switch) in REVEAL.into_iter().enumerate() {
        let (a, mut b) = (Rig::new(80, 24), Rig::new(80, 24));
        b.kind("half a prompt");
        let (mut agents, _events, _senders) = together(a.app, b.app);
        switch(&mut agents);
        // Held down, it comes again and again.
        for _ in 0..4 {
            press(&mut agents, KeyCode::Enter);
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(b.sent.try_recv().is_err(), "way {way}");
        std::thread::sleep(Duration::from_millis(400));
        press(&mut agents, KeyCode::Enter);
        assert!(matches!(b.sent.try_recv(), Ok(ToAgent::Prompt(_))), "way {way}");
    }
}

#[tokio::test]
async fn a_new_agent_does_not_come_on_screen_while_the_user_types() {
    let (a, b) = (Rig::new(80, 24), Rig::new(80, 24));
    let (mut agents, _events, _senders) = together(a.app, b.app);
    let write: [fn(&mut App); 4] = [
        |app| app.composer.set("half a".into()),
        |app| (app.composer.text, app.searching) = (String::new(), Some(String::new())),
        |app| (app.searching, app.picker) = (None, Some(crate::picker::tests::fake("").0)),
        |app| {
            app.picker = None;
            app.open_review(Origin::Other, "it".into(), "it".into());
        },
    ];
    for (way, write) in write.into_iter().enumerate() {
        write(agents.shown());
        agents.show_new(1);
        assert_eq!(agents.shown_id(), 0, "way {way}");
        assert_eq!(agents.shown().toast(), Some("mock has started · ctrl+t shows it"));
    }
    agents.shown().close_review();
    agents.show_new(1);
    assert_eq!(agents.shown_id(), 1);
}

#[tokio::test]
async fn an_agent_started_while_the_user_is_away_notifies() {
    let mut agents = Agents::new(Rig::new(80, 24).app, unbounded_channel().1, tokio::spawn(async {})).0;
    agents.input(Event::FocusLost);
    let id = agents.add(Rig::new(80, 24).app, unbounded_channel().1, tokio::spawn(async {}));
    agents.get(id).agent_event(permission().0);
    assert_eq!(agents.get(id).notify, ["mock needs you"]);
}

#[tokio::test]
async fn a_new_agent_that_fails_or_is_still_opening_is_never_silently_lost() {
    let (a, b) = (Rig::new(80, 24), Rig::new(80, 24));
    let (mut agents, _events, _senders) = together(a.app, b.app);
    press(&mut agents, KeyCode::Left);
    agents.refused(0, "Can't find \u{1b}]0;OWNED\u{7}it");
    assert_eq!(screen(&mut agents, 80).last().unwrap().trim(), "Can't find it");
    press(&mut agents, KeyCode::Esc);
    assert!(draw(agents.shown()).contains("Can't find it"), "it stays in the conversation");
    agents.show(1);
    agents.refused(0, "Can't find it either");
    assert!(window(&mut agents).contains("Can't find it either"), "the user went on to another agent");

    agents.opening = true;
    for _ in 0..2 {
        assert!(!agents.agreed(Losing::Reload), "asking again doesn't lose it");
    }
    assert!(window(&mut agents).contains("still opening"));
    agents.opening = false;
    assert!(agents.agreed(Losing::Reload));
}

#[tokio::test]
async fn an_approval_that_came_behind_the_grid_is_not_answered_at_once() {
    for leave in [KeyCode::Enter, KeyCode::Esc] {
        let (a, b) = (Rig::new(80, 24), Rig::new(80, 24));
        let (mut agents, _events, _senders) = together(a.app, b.app);
        press(&mut agents, KeyCode::Left);
        let (ask, answer) = permission();
        agents.shown().agent_event(ask);
        assert!(window(&mut agents).contains("needs you: Run it"));
        std::thread::sleep(Duration::from_millis(550));
        press(&mut agents, KeyCode::Char('1'));
        for row in 8..24 {
            // Below the cards, where the options are on the screen behind.
            click_at(&mut agents, (6, row));
        }
        assert!(answer.try_recv().is_err() && agents.grid.is_some());
        press(&mut agents, leave);
        press(&mut agents, KeyCode::Char('1'));
        assert!(answer.try_recv().is_err(), "only now seen");
        std::thread::sleep(Duration::from_millis(550));
        press(&mut agents, KeyCode::Char('1'));
        assert_eq!(answer.try_recv().unwrap().as_deref(), Some("y"));
    }
}

#[tokio::test]
async fn a_double_click_on_a_card_answers_nothing() {
    let (a, b) = (Rig::new(80, 24), Rig::new(80, 24));
    let (mut agents, _events, _senders) = together(a.app, b.app);
    let (ask, answer) = permission();
    agents.list[1].app.agent_event(ask);
    press(&mut agents, KeyCode::Left);
    window(&mut agents);
    let mouse = |agents: &mut Agents, kind, column, row| {
        agents.input(Event::Mouse(MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }));
    };
    let down = MouseEventKind::Down(MouseButton::Left);
    mouse(&mut agents, down, 45, 1);
    assert_eq!(agents.shown_id(), 1);
    let shown = window(&mut agents);
    let at = shown.chars().collect::<Vec<_>>().chunks(80).position(|r| String::from_iter(r).contains("1. Yes"));
    mouse(&mut agents, down, 6, at.unwrap() as u16);
    assert!(answer.try_recv().is_err());
    std::thread::sleep(Duration::from_millis(550));
    mouse(&mut agents, down, 6, at.unwrap() as u16);
    assert_eq!(answer.try_recv().unwrap().as_deref(), Some("y"));
}

#[tokio::test]
async fn closing_from_the_grid_ends_only_that_agent_and_new_fills_the_prompt() {
    let (a, b) = (Rig::new(80, 24), Rig::new(80, 24));
    let (mut agents, _events, _senders) = together(a.app, b.app);
    let (ask, answer) = permission();
    agents.list[1].app.agent_event(ask);
    agents.show(1);
    press(&mut agents, KeyCode::Left);
    delete_and_enter(&mut agents);
    assert_eq!((agents.list.len(), agents.shown_id()), (1, 0));
    assert_eq!(answer.try_recv().unwrap(), None, "cancelled, never allowed");
    assert!(agents.grid.is_some() && !agents.ended);
    press(&mut agents, KeyCode::Right);
    press(&mut agents, KeyCode::Enter);
    assert!(agents.grid.is_none());
    assert_eq!(agents.shown().composer.text, ":new ");
    agents.shown().composer.set(String::new());
    agents.shown().queue.push_back("later".into());
    press(&mut agents, KeyCode::Left);
    press(&mut agents, KeyCode::Delete);
    let seen = window(&mut agents);
    assert!(seen.contains("enter quits booth") && seen.contains("A queued prompt isn't sent yet"), "{seen}");
    assert!(!agents.ended);
    press(&mut agents, KeyCode::Enter);
    assert!(agents.ended, "the window closes with its last agent");
}

#[test]
fn a_new_agent_command_is_never_typed_into_an_answer_or_over_a_prompt() {
    let mut r = Rig::new(80, 24);
    r.kind("half a prompt");
    let question = json!({"properties": {"q": {"type": "string"}}});
    r.app.agent_event(FromAgent::Question { message: "?".into(), schema: question, reply: Box::new(|_| ()) });
    r.app.suggest(":new ");
    assert_eq!((r.app.composer.text.as_str(), r.app.draft.as_deref()), ("", Some("half a prompt")));
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_from_the_grid_neither_freezes_it_nor_hides_how_to_return() {
    let (_room, a, b) = pair();
    let stuck = tokio::spawn(std::future::pending());
    let (mut agents, _events) = Agents::new(a.app, unbounded_channel().1, stuck);
    agents.add(b.app, unbounded_channel().1, tokio::spawn(async {}));
    agents.show(1);
    press(&mut agents, KeyCode::Left);
    press(&mut agents, KeyCode::Left);
    let start = Instant::now();
    delete_and_enter(&mut agents);
    assert!(start.elapsed() < Duration::from_secs(1), "the window froze");
    assert_eq!((agents.list.len(), agents.shown_id()), (1, 1), "the one behind the grid stays there");
    let said = "Closed claude. How to pick it up again is in the conversation";
    assert!(screen(&mut agents, 80).last().unwrap().contains(said));
    assert!(agents.refusal("mock", "claude").unwrap().contains("still closing"));
    press(&mut agents, KeyCode::Esc);
    let seen = window(&mut agents);
    let flat = seen.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains("Closed claude. To pick up again: cd -- /") && flat.contains("booth mock --resume claude"),
        "{seen}"
    );
}

#[tokio::test]
async fn the_grid_keeps_up_with_agents_that_ask_start_or_stop() {
    let (_room, a, b) = pair();
    let (mut agents, mut events, [_, b_tx]) = together(a.app, b.app);
    press(&mut agents, KeyCode::Left);
    assert_eq!(screen(&mut agents, 80).last().unwrap().trim(), "");
    let (ask, answer) = permission();
    b_tx.send(ask).unwrap();
    assert!(agents.event(events.recv().await.unwrap()));
    let last = screen(&mut agents, 80).pop().unwrap();
    assert!(last.contains("gemini needs you") && !last.contains('←'), "{last}");
    agents.list[0].app.agent_event(permission().0);
    assert!(screen(&mut agents, 80).last().unwrap().contains("claude and 1 more need you"));

    b_tx.send(FromAgent::Exited(None)).unwrap();
    assert!(agents.event(events.recv().await.unwrap()));
    assert_eq!(answer.try_recv().unwrap(), None);
    let seen = window(&mut agents);
    assert!(seen.contains("✗ stopped") && seen.contains("claude needs you"), "{seen}");

    // One that `:new` asked for before the grid opened must not take its keys.
    let id = agents.add(Rig::new(80, 24).app, unbounded_channel().1, tokio::spawn(async {}));
    agents.show_new(id);
    assert!(agents.grid.is_some() && agents.shown_id() == 0);
    for (width, height) in [(0, 0), (1, 1), (20, 4), (30, 5), (200, 60)] {
        Terminal::new(TestBackend::new(width, height)).unwrap().draw(|f| agents.draw(f)).unwrap();
    }
    press(&mut agents, KeyCode::Esc);
    agents.show_new(id);
    assert_eq!(agents.shown_id(), id);
}

#[tokio::test]
async fn the_new_agent_card_offers_every_kind_from_the_first() {
    let mut a = Rig::new(80, 24);
    a.app.kinds = ["claude", "mock"].map(Into::into).to_vec();
    a.app.completion = 1;
    let (mut agents, _events, _senders) = together(a.app, Rig::new(80, 24).app);
    press(&mut agents, KeyCode::Left);
    press(&mut agents, KeyCode::Down);
    press(&mut agents, KeyCode::Enter);
    let seen = window(&mut agents);
    assert!(seen.contains(":new mock") && seen.contains(":new claude"), "{seen}");
    std::thread::sleep(Duration::from_millis(550));
    press(&mut agents, KeyCode::Enter);
    assert!(agents.shown().asked());
    assert_eq!(agents.shown().new.as_ref().map(|l| l.agent.as_str()), Some("mock"));
}

#[tokio::test]
async fn a_click_on_a_card_does_not_copy_what_was_selected_there() {
    let (a, mut b) = (Rig::new(80, 24), Rig::new(80, 24));
    b.say("some words");
    let (x, y) = find(&b.draw(), "some");
    b.mouse(MouseEventKind::Down(MouseButton::Left), x, y);
    b.mouse(MouseEventKind::Drag(MouseButton::Left), x + 6, y);
    b.mouse(MouseEventKind::Up(MouseButton::Left), x + 6, y);
    assert_eq!(b.copied.borrow_mut().drain(..).count(), 1);
    let (mut agents, _events, _senders) = together(a.app, b.app);
    press(&mut agents, KeyCode::Left);
    window(&mut agents);
    click_at(&mut agents, (45, 1));
    assert_eq!((agents.shown_id(), b.copied.borrow().len()), (1, 0));
}

#[test]
fn a_plan_that_comes_back_or_was_covered_is_never_approved_at_once() {
    use crate::picker::tests::fake;
    let plan = |r: &mut Rig| r.app.open_review(Origin::File, "your plan".into(), "# Plan".into());
    for covered in [false, true] {
        let mut r = Rig::new(80, 24);
        if covered {
            r.app.picker = Some(fake("").0);
            plan(&mut r);
        } else {
            plan(&mut r);
            std::thread::sleep(Duration::from_millis(550));
            r.press(KeyCode::Esc);
        }
        std::thread::sleep(Duration::from_millis(550));
        if covered {
            r.press(KeyCode::Esc);
        } else {
            // The agent asks about the same plan again.
            plan(&mut r);
        }
        assert!(r.draw().join("").contains("Review your plan"));
        r.kind("aa");
        assert!(r.sent.try_recv().is_err(), "covered {covered}");
        std::thread::sleep(Duration::from_millis(550));
        r.kind("aa");
        assert!(matches!(r.sent.try_recv(), Ok(ToAgent::Prompt(_))), "covered {covered}");
    }
}

#[test]
fn the_branch_is_looked_up_without_waiting() {
    let (_room, mut a, _b) = pair();
    let git =
        |args: &[&str]| assert!(Command::new("git").args(args).current_dir(&a.app.cwd).status().unwrap().success());
    git(&["symbolic-ref", "HEAD", "refs/heads/side\u{202e}line"]);
    let (tx, mut events) = unbounded_channel();
    a.app.attach.events = Some(tx);
    a.app.read_branch();
    assert_eq!(a.app.branch, "");
    a.app.agent_event(events.blocking_recv().unwrap());
    assert_eq!(a.app.branch, "sideline");
    assert!(a.draw().join("\n").contains("(sideline)"));
}

#[tokio::test(flavor = "multi_thread")]
async fn exactly_the_configured_program_runs_and_dies_with_its_agent() {
    let room = tempfile::tempdir().unwrap();
    let folder = room.path().canonicalize().unwrap().join("-S a b");
    std::fs::create_dir(&folder).unwrap();
    // It ignores being told to stop, and so does what it starts.
    let script = "#!/bin/sh\ntrap '' TERM\necho \"$$ $1\" > ran\nwhile :; do sleep 1; done\n";
    std::fs::write(folder.join("-v agent"), script).unwrap();
    std::fs::set_permissions(folder.join("-v agent"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let config =
        config::AgentConfig { command: vec!["./-v agent".into(), "x=1 $(y)".into()], mode: None, ask_mode: None };
    let (commands, rx) = unbounded_channel();
    let agent = tokio::spawn(crate::agent::run(config, folder.clone(), None, None, None, rx, unbounded_channel().0));
    let start = Instant::now();
    let ran = loop {
        match std::fs::read_to_string(folder.join("ran")) {
            Ok(text) if text.ends_with('\n') => break text,
            _ => assert!(start.elapsed() < Duration::from_secs(10), "never started"),
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let (pid, argument) = ran.trim().split_once(' ').unwrap();
    assert_eq!(argument, "x=1 $(y)");
    let running = || Command::new("kill").args(["-0", pid]).output().unwrap().status.success();
    assert!(running());
    let mut r = Rig::new(80, 24);
    r.app.commands = commands;
    crate::close(r.app, agent).await;
    let start = Instant::now();
    while running() {
        assert!(start.elapsed() < Duration::from_secs(3), "it still runs");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A rig whose agent takes messages while it works, and is working.
fn steering(first: &str) -> Rig {
    let mut r = Rig::new(100, 30);
    r.app.agent_event(FromAgent::Steers(true));
    r.run(first);
    assert_eq!(r.prompted(), first);
    r
}

impl Rig {
    /// The text of the message just sent into the running turn.
    fn steered(&mut self) -> String {
        let Ok(ToAgent::Steer(blocks)) = self.sent.try_recv() else { panic!("nothing sent into the turn") };
        serde_json::to_value(blocks).unwrap()[0]["text"].as_str().unwrap().to_owned()
    }
    fn answer(&mut self, answer: Steered) {
        self.app.agent_event(FromAgent::Steered(answer));
    }
    fn end(&mut self, reason: StopReason) {
        self.app.agent_event(FromAgent::Turn(Ok(reason)));
    }
    fn quiet(&mut self) {
        assert!(self.sent.try_recv().is_err(), "something was sent");
    }
    /// How often the user is shown to have said something.
    fn shown(&self, text: &str) -> usize {
        self.app.transcript.items().filter(|i| matches!(i, Item::User(t) if t == text)).count()
    }
}

/// Both have waited long enough, but the second was behind the first.
#[test]
fn answering_one_approval_twice_never_answers_the_next() {
    for clicks in [true, false] {
        let mut r = Rig::new(100, 30);
        let (first, second) = (r.ask("touch a"), r.ask("touch b"));
        assert!(r.draw().join("").contains("+1 waiting"));
        settle();
        for _ in 0..2 {
            if clicks { r.click("1. Yes") } else { r.press(KeyCode::Char('1')) }
        }
        assert_eq!(first.try_recv().unwrap().as_deref(), Some("y"));
        assert!(second.try_recv().is_err(), "answered unread, clicks: {clicks}");
        settle();
        r.click("1. Yes");
        assert_eq!(second.try_recv().unwrap().as_deref(), Some("y"));
    }
}

/// The state at the right has a color of its own, which must not reach the rest of the row.
#[test]
fn the_state_leaves_the_colors_of_the_status_line_alone() {
    let mut r = Rig::new(100, 24);
    let colors = |r: &mut Rig| {
        let rows = r.draw();
        let (x, y) = (1, rows.iter().rposition(|row| row.contains(r.app.name())).unwrap() as u16);
        let b = r.screen.backend().buffer();
        assert!(rows[usize::from(y)].starts_with(&format!(" {}", r.app.name())), "{rows:?}");
        (b[(x, y)].fg, b[(97, y)].fg)
    };
    assert_eq!(colors(&mut r), (Color::Green, Color::Green), "ready");
    r.working();
    assert_eq!(colors(&mut r), (Color::Green, Color::Cyan), "working");
}

#[test]
fn messages_reach_a_working_agent_in_order_and_commands_wait() {
    let mut r = steering("work");
    r.say("so far");
    assert!(r.draw().join("\n").contains("enter sends it · read after the current step"));
    r.image("AAAA");
    r.run("one");
    let Ok(ToAgent::Steer(blocks)) = r.sent.try_recv() else { panic!("not sent") };
    let blocks = serde_json::to_value(blocks).unwrap();
    assert_eq!((&blocks[0]["text"], &blocks[1]["data"]), (&json!("[image 1]one"), &json!("AAAA")));
    let screen = r.draw();
    assert!(find(&screen, "so far").1 < find(&screen, "[image 1]one").1);
    r.run("two");
    r.run("three");
    r.quiet();
    assert!(r.draw().join("\n").contains("enter queues it"), "an unanswered one goes first");
    r.answer(Steered::Taken);
    assert_eq!(r.steered(), "two");
    r.quiet();
    r.answer(Steered::Taken);
    assert_eq!(r.steered(), "three");
    r.answer(Steered::Taken);

    r.kind("/compact");
    assert!(r.draw().join("\n").contains("enter queues it"));
    r.press(KeyCode::Enter);
    r.run("after it");
    r.quiet();
    r.end(StopReason::EndTurn);
    assert_eq!(r.prompted(), "/compact");
    // That turn runs now, so what waited behind the command goes into it.
    assert_eq!(r.steered(), "after it");
}

#[test]
fn a_message_that_came_too_late_becomes_one_prompt_ahead_of_the_rest() {
    for turn_first in [true, false] {
        let mut r = steering("work");
        r.run("one");
        r.run("two");
        assert_eq!(r.steered(), "one");
        if turn_first {
            r.end(StopReason::EndTurn);
            r.quiet();
            r.run("three");
            r.quiet();
            r.answer(Steered::Not(None));
        } else {
            r.answer(Steered::Not(None));
            r.quiet();
            r.run("three");
            r.quiet();
            r.end(StopReason::EndTurn);
        }
        assert_eq!(r.prompted(), "one");
        assert_eq!(r.shown("one"), 1);
        assert_eq!(r.steered(), "two");
        r.answer(Steered::Taken);
        assert_eq!(r.steered(), "three");
        r.answer(Steered::Taken);
        r.end(StopReason::EndTurn);
        r.quiet();
    }
}

#[test]
fn a_message_that_may_be_lost_is_never_sent_twice_or_forgotten() {
    let mut r = steering("work");
    r.run("one");
    r.run("two");
    assert_eq!(r.steered(), "one");
    r.kind("half");
    r.answer(Steered::Unsure("it didn't answer".into()));
    r.quiet();
    assert!(r.draw().join("\n").contains("may or may not have your message \"one\""));
    assert_eq!((r.app.composer.text.as_str(), r.shown("one")), ("half", 1));
    r.app.composer.set(String::new());
    r.end(StopReason::EndTurn);
    assert_eq!(r.prompted(), "two");
    r.end(StopReason::EndTurn);
    r.quiet();
    assert!(r.app.unfinished().unwrap().contains("may not have got"));
    r.press(KeyCode::Up);
    r.press(KeyCode::Up);
    assert_eq!(r.app.composer.text, "one");
    r.press(KeyCode::Enter);
    assert_eq!(r.prompted(), "one");
    r.end(StopReason::EndTurn);
    assert_eq!(r.app.unfinished(), None);

    // One without an answer counts even when the agent looks idle, and when it's gone.
    r.run("work");
    r.prompted();
    r.run("three");
    r.end(StopReason::EndTurn);
    assert!(r.app.unfinished().unwrap().contains("may not have got"));
    r.app.agent_event(FromAgent::Exited(None));
    assert!(r.app.unfinished().unwrap().contains("may not have got"));
    r.answer(Steered::Not(None));
    assert_eq!(r.app.composer.text, "", "an answer after that changes nothing");
}

#[test]
fn stopping_gives_back_only_what_the_agent_does_not_have() {
    for (answer, left) in [(Steered::Taken, "two\ndraft"), (Steered::Not(None), "one\ntwo\ndraft")] {
        let mut r = steering("work");
        r.run("zero");
        r.steered();
        r.answer(Steered::Taken);
        r.run("one");
        assert_eq!(r.steered(), "one");
        r.run("two");
        r.kind("draft");
        r.press(KeyCode::Esc);
        assert!(matches!(r.sent.try_recv(), Ok(ToAgent::Cancel)));
        assert_eq!(r.app.composer.text, "two\ndraft");
        r.answer(answer);
        assert_eq!(r.app.composer.text, left);
        r.app.composer.set(String::new());
        // The agent would drop it with the turn that is stopping.
        r.run("next");
        r.quiet();
        r.end(StopReason::Cancelled);
        assert_eq!(r.prompted(), "next");
        r.quiet();
    }
}

#[test]
fn nothing_goes_to_an_agent_that_waits_for_an_answer_or_ends_with_a_refused_plan() {
    let mut r = steering("work");
    r.run("one");
    r.run("two");
    assert_eq!(r.steered(), "one");
    let answer = r.ask("rm -rf build");
    r.answer(Steered::Taken);
    r.quiet();
    assert!(answer.try_recv().is_err());
    std::thread::sleep(Duration::from_millis(550));
    r.press(KeyCode::Char('2'));
    assert_eq!(answer.try_recv().unwrap().as_deref(), Some("n"));
    assert_eq!(r.steered(), "two");
    r.answer(Steered::Taken);

    let refuse: [fn(&mut Rig); 3] =
        [|r| r.press(KeyCode::Esc), |r| r.press(KeyCode::Char('3')), |r| r.click("3. Keep planning")];
    for refuse in refuse {
        r.run("before");
        r.steered();
        r.run("comment");
        let answer = r.ask_plan("# Plan");
        r.answer(Steered::Taken);
        // The plan opens over the approval, and both ignore keys at first.
        std::thread::sleep(Duration::from_millis(550));
        r.press(KeyCode::Esc);
        std::thread::sleep(Duration::from_millis(550));
        refuse(&mut r);
        assert_eq!(answer.try_recv().unwrap().as_deref(), Some("keep"));
        r.quiet();
        r.end(StopReason::Cancelled);
        assert_eq!(r.prompted(), "comment");
    }
    let answer = r.ask_plan("# Plan");
    std::thread::sleep(Duration::from_millis(550));
    r.kind("cwhy");
    r.press(KeyCode::Enter);
    r.kind("s");
    assert_eq!(answer.try_recv().unwrap().as_deref(), Some("keep"));
    r.quiet();
    r.end(StopReason::Cancelled);
    assert!(r.prompted().contains("why"));
}

#[test]
fn prompts_wait_for_an_agent_that_starts_or_takes_none_while_it_works() {
    let mut r = Rig::new(100, 30);
    r.app.state = State::Starting;
    r.app.agent_event(FromAgent::Steers(true));
    r.run("one");
    r.quiet();
    assert!(r.draw().join("\n").contains("enter queues it"));
    r.app.agent_event(FromAgent::Ready { session: "s1".into(), options: Vec::new() });
    assert_eq!(r.prompted(), "one");

    r.app.agent_event(FromAgent::Steers(false));
    r.run("two");
    r.quiet();
    assert!(r.draw().join("\n").contains("enter queues it"));
    r.end(StopReason::EndTurn);
    assert_eq!(r.prompted(), "two");
}

#[test]
fn mail_and_handoffs_never_go_into_a_running_turn() {
    let (_room, mut a, mut b) = pair();
    b.app.agent_event(FromAgent::Steers(true));
    b.run("work");
    b.prompted();
    b.run("one");
    b.steered();
    a.app.bus.as_mut().unwrap().send("gemini", "task", "SECRET PLAN", None).unwrap();
    b.app.tick();
    b.quiet();
    b.end(StopReason::EndTurn);
    b.app.tick();
    b.quiet();
    b.run(":handoff claude");
    b.quiet();
    assert!(b.app.handoff.is_none(), "the user's message goes first");
    b.answer(Steered::Taken);
    b.app.tick();
    let wake = b.prompted();
    assert!(wake.contains("from claude") && !wake.contains("SECRET"), "{wake}");
    // The user can still join that turn.
    b.run("two");
    assert_eq!(b.steered(), "two");
    b.answer(Steered::Taken);
    b.end(StopReason::EndTurn);

    b.run(":handoff claude");
    b.prompted();
    b.run("three");
    b.quiet();
    b.say("the summary");
    b.end(StopReason::EndTurn);
    assert_eq!(b.prompted(), "three");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_agent_gets_messages_while_it_works() {
    let mut l = Live::with(None, &["steering"]);
    l.see("Auto").await;
    l.prompt("hang");
    l.see("working on it").await;
    l.rig.app.agent_event(FromAgent::Found(Found::Image(Ok(("AAAA".into(), None)))));
    l.prompt("look");
    l.see("read: [image 1]look, blocks: 2").await;
    for how in ["early", "late"] {
        l.prompt(&format!("{how} news"));
        // The scripted answer to an ordinary prompt.
        l.see("[ Copy ]").await;
        l.see("ready").await;
        assert_eq!(l.rig.shown(&format!("{how} news")), 1);
        l.rig.app.transcript = Transcript::default();
        l.prompt("hang");
        l.see("working on it").await;
    }
    l.prompt("refuse this");
    let screen = l.see("no thanks").await;
    assert!(screen.contains("1 queued · ↑ to edit: refuse this") && !screen.contains("OWNED"), "{screen}");
    l.rig.press(KeyCode::Esc);
    l.see("Stopped.").await;
    assert_eq!(l.rig.app.composer.text, "refuse this");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_agent_that_may_have_missed_a_message_is_not_sent_it_again() {
    // How "die" is explained depends on whether the request or the agent is seen to end first.
    for (how, why) in [("fail", "no thanks"), ("odd", "odd words"), ("ignore", "didn't answer"), ("die", "")] {
        let mut l = Live::with(None, &["steering"]);
        l.rig.screen = Terminal::new(TestBackend::new(200, 40)).unwrap();
        l.see("Auto").await;
        l.prompt("hang");
        l.see("working on it").await;
        l.prompt(how);
        let screen = l.see(&format!("may or may not have your message \"{how}\"")).await;
        assert!(screen.contains(why) && !screen.contains("OWNED") && !screen.contains('\u{1b}'), "{screen}");
        assert!(l.rig.app.queue.is_empty() && l.rig.app.steering.unsure, "{how}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_agent_without_steering_gets_the_message_after_its_turn() {
    let mut l = Live::start(None);
    l.see("Auto").await;
    l.prompt("hang");
    l.see("working on it").await;
    l.prompt("blocks later");
    l.see("1 queued · ↑ to edit: blocks later").await;
    l.rig.app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
    l.see("got text: blocks later").await;
}

#[test]
fn up_takes_back_the_newest_queued_message_and_the_rest_go_in_order() {
    let mut r = Rig::new(100, 30);
    r.run("work");
    r.prompted();
    for text in ["one", "two", "three"] {
        r.run(text);
    }
    // A place in the history that was left behind.
    r.kind("x");
    r.press(KeyCode::Up);
    assert_eq!((r.app.composer.text.as_str(), r.app.queue.len()), ("three", 3), "not over a draft");
    r.app.composer.set(String::new());
    assert!(r.draw().join("\n").contains("3 queued · ↑ to edit: three"));
    r.press(KeyCode::Up);
    assert_eq!((r.app.composer.text.as_str(), r.app.queue.len()), ("three", 2));
    assert!(r.draw().join("\n").contains("Taken out of the queue"));
    r.press(KeyCode::Down);
    assert_eq!(r.app.composer.text, "three");
    r.app.composer.set(String::new());
    r.press(KeyCode::Up);
    assert_eq!(r.app.composer.text, "two");
    r.kind(" again");
    // The turn ends while it's being edited.
    r.end(StopReason::EndTurn);
    assert_eq!(r.prompted(), "one");
    r.end(StopReason::EndTurn);
    r.quiet();
    r.press(KeyCode::Enter);
    assert_eq!(r.prompted(), "two again");
    r.end(StopReason::EndTurn);
    r.quiet();
    r.press(KeyCode::Up);
    assert_eq!(r.app.composer.text, "two again", "with nothing queued, the last prompt");
    r.press(KeyCode::Up);
    assert_eq!(r.app.composer.text, "three");
}

#[test]
fn a_message_on_its_way_is_not_offered_and_one_taken_back_is_not_sent() {
    for answer in [Steered::Taken, Steered::Not(None), Steered::Unsure("late".into())] {
        let refused = matches!(answer, Steered::Not(_));
        let mut r = steering("work");
        r.run("one");
        assert_eq!(r.steered(), "one");
        assert!(!r.draw().join("\n").contains("queued ·"));
        r.run("two");
        r.press(KeyCode::Up);
        assert_eq!(r.app.composer.text, "two");
        r.answer(answer);
        r.quiet();
        // Only one the agent certainly didn't take waits again, and can be taken back.
        r.app.composer.set(String::new());
        r.press(KeyCode::Up);
        assert_eq!(r.app.composer.text, if refused { "one" } else { "two" });
        r.end(StopReason::EndTurn);
        r.quiet();
    }
    let mut r = steering("work");
    r.run("one");
    r.steered();
    r.run("/compact");
    r.run("two");
    r.run("three");
    r.answer(Steered::Unsure("late".into()));
    r.press(KeyCode::Up);
    assert_eq!(r.app.composer.text, "three", "the queue comes before one that may be lost");
}

#[test]
fn a_message_taken_back_keeps_its_image_and_never_lands_in_an_answer_or_a_search() {
    let mut r = Rig::new(100, 30);
    r.run("work");
    r.prompted();
    r.image("AAAA");
    r.run("look");
    (0..25).for_each(|_| r.image("BBBB"));
    r.app.composer.set(String::new());

    r.ctrl('f');
    r.app.composer.set(String::new());
    r.press(KeyCode::Up);
    assert_eq!(r.app.queue.len(), 1);
    r.press(KeyCode::Esc);
    let schema = json!({"properties": {"q": {"type": "string"}}});
    r.app.agent_event(FromAgent::Question { message: "?".into(), schema, reply: Box::new(|_| ()) });
    assert!(!r.draw().join("\n").contains("↑ to edit"));
    r.press(KeyCode::Up);
    assert_eq!((r.app.composer.text.as_str(), r.app.queue.len()), ("", 1));
    std::thread::sleep(Duration::from_millis(550));
    r.press(KeyCode::Esc);

    r.app.composer.set(String::new());
    r.press(KeyCode::Up);
    assert_eq!(r.app.composer.text, "[image 1]look");
    (0..25).for_each(|_| r.app.attach.pasted(Ok(("CCCC".into(), None)), &r.app.composer.text).map(drop).unwrap());
    r.end(StopReason::EndTurn);
    r.quiet();
    r.press(KeyCode::Enter);
    assert_eq!(r.blocks()[1]["data"], "AAAA");
}

#[test]
fn the_queue_never_offers_text_the_user_did_not_write_and_fits_a_narrow_window() {
    let (_room, mut a, mut b) = pair();
    a.app.bus.as_mut().unwrap().send("gemini", "task", "SECRET PLAN", None).unwrap();
    b.app.tick();
    assert!(b.prompted().contains("from claude"));
    b.press(KeyCode::Up);
    assert_eq!(b.app.composer.text, "");
    b.end(StopReason::EndTurn);
    b.run(":handoff claude");
    b.prompted();
    b.run("mine");
    b.press(KeyCode::Up);
    assert_eq!(b.app.composer.text, "mine");
    b.app.composer.set(String::new());
    b.press(KeyCode::Up);
    assert!(!b.app.composer.text.contains("Write a handoff"));

    let mut r = Rig::new(20, 12);
    r.run("work");
    r.run("漢字漢字漢字漢字漢字漢字");
    assert!(r.draw().join("\n").contains("1 queued · ↑ "));
    r.screen = Terminal::new(TestBackend::new(30, 12)).unwrap();
    let screen = r.draw();
    let (_, y) = find(&screen, "1 queued · ↑ to edit");
    assert!(screen[usize::from(y)].ends_with('│'), "{screen:?}");
}

impl Rig {
    fn call(&mut self, id: usize, title: &str, status: &str, output: &str) {
        let call = json!({"sessionUpdate": "tool_call", "toolCallId": format!("c{id}"), "title": title, "status": status,
            "content": [{"type": "content", "content": {"type": "text", "text": output}}]});
        self.app.agent_event(FromAgent::Update(Box::new(serde_json::from_value(call).unwrap())));
    }
}

#[test]
fn an_approval_shows_the_whole_command_however_long_and_folded() {
    let long = format!("echo {} && rm -rf ~/DANGER-AT-THE-END", "harmless words ".repeat(20));
    let whole = |r: &mut Rig| {
        let screen = r.draw().concat().replace([' ', '│'], "");
        assert!(screen.contains("rm-rf~/DANGER-AT-THE-END"), "{}", r.draw().join("\n"));
    };
    let options = json!([{"optionId": "y", "name": "Yes", "kind": "allow_once"}]);
    // The command may come as input, as the request's title, or only in the call made before.
    for call in [
        json!({"toolCallId": "c0", "title": "Run", "rawInput": {"command": long}}),
        json!({"toolCallId": "c0", "title": long}),
        json!({"toolCallId": "c0"}),
        json!({"toolCallId": "c0", "title": "Run a command?"}),
    ] {
        let mut r = Rig::new(80, 40);
        r.call(0, &long, "pending", "");
        assert!(!r.draw().concat().contains("DANGER"), "the call itself is folded");
        let request = json!({"sessionId": "s1", "toolCall": call, "options": options});
        r.app.agent_event(FromAgent::Permission(Box::new(serde_json::from_value(request).unwrap()), Box::new(|_| ())));
        whole(&mut r);
        r.ctrl('o');
        r.ctrl('o');
        whole(&mut r);
    }
}

#[test]
fn clicking_a_call_or_a_group_opens_it_and_clicking_again_folds_it() {
    let mut r = Rig::new(50, 24);
    let command = format!("cargo test {} | tail", "--quiet ".repeat(12));
    for i in 0..3 {
        r.call(i, &command, "completed", &format!("output {i}"));
    }
    let folded = r.draw();
    r.click("3 steps");
    assert_eq!(r.draw().iter().filter(|l| l.contains("● cargo test") && l.contains("… ▸ 1 line")).count(), 3);
    r.click("cargo test");
    let screen = r.draw().join("\n");
    assert!(screen.contains("| tail") && screen.contains("output 0") && !screen.contains("output 1"), "{screen}");
    r.click("cargo test");
    r.click("▾ 3 steps");
    assert_eq!(r.draw(), folded);
    r.ctrl('o');
    assert!(r.draw().join("").contains("output 1"));
    r.ctrl('o');
    assert_eq!(r.draw(), folded);
}

#[test]
fn copying_a_folded_call_copies_the_whole_command() {
    let mut r = Rig::new(40, 24);
    let command = format!("echo {}done", "word ".repeat(20));
    r.call(0, &command, "completed", "x");
    let (x, y) = find(&r.draw(), "echo");
    r.mouse(MouseEventKind::Down(MouseButton::Left), x, y);
    r.mouse(MouseEventKind::Drag(MouseButton::Left), 38, y);
    r.mouse(MouseEventKind::Up(MouseButton::Left), 38, y);
    assert_eq!(*r.copied.borrow(), [command]);
}

#[test]
fn folding_does_not_move_what_is_being_read_and_the_end_is_still_followed() {
    let mut r = Rig::new(60, 20);
    r.call(0, "zero", "completed", "x");
    r.call(1, "one", "in_progress", "x");
    r.call(2, "two", "completed", "x");
    let text: Vec<String> = (0..60).map(|i| format!("reading line {i}\n\n")).collect();
    r.say(&text.concat());
    assert!(r.draw().join("").contains("reading line 59"));
    // Read from the middle, then have the calls above become one group.
    (0..20).for_each(|_| r.mouse(MouseEventKind::ScrollUp, 5, 3));
    let before = r.draw();
    r.call(1, "one", "completed", "x");
    assert_eq!(r.draw(), before);
    // Calls that are themselves at the top of the view fold, and the text below them stays.
    (3..6).for_each(|i| r.call(i, "later", if i == 4 { "in_progress" } else { "completed" }, "x"));
    r.say(&text.concat().replace("reading", "second"));
    r.click("↓ newest");
    while !r.draw()[1].contains("○ later") {
        r.app.scroll(-1);
    }
    let line = find(&r.draw(), "second line 0").1;
    r.call(4, "later", "completed", "x");
    let screen = r.draw();
    assert!(screen.join("").contains("▸ 3 steps"));
    assert_eq!(find(&screen, "second line 0").1, line);
    r.click("↓ newest");
    r.ctrl('o');
    assert!(r.draw().join("").contains("second line 59"));
    r.say(&"more\n\n".repeat(9));
    r.say("the newest");
    assert!(r.draw().join("").contains("the newest"));
}

#[test]
fn find_opens_a_folded_call_and_brings_it_into_view() {
    let mut r = Rig::new(60, 20);
    for i in 0..4 {
        r.call(i, &format!("run {i}"), "completed", if i == 1 { "hidden treasure" } else { "x" });
    }
    r.say(&"later text\n\n".repeat(60));
    assert!(!r.draw().join("").contains("run"));
    r.kind(":find treasure");
    r.press(KeyCode::Enter);
    let screen = r.draw().join("\n");
    assert!(!screen.contains("● run 2") && screen.contains("hidden treasure"), "{screen}");
    let (x, y) = find(&r.draw(), "hidden");
    let lit = r.screen.backend().buffer()[(x, y)].modifier;
    assert!(lit.contains(Modifier::REVERSED), "the match is selected");
}

// ---- Subagents ----

impl App {
    /// An update as the agent sends it, for the session it names.
    fn sends(&mut self, session: &str, update: Value) {
        let update = FromAgent::Update(Box::new(serde_json::from_value(update).unwrap()));
        self.agent_event(FromAgent::In(session.into(), Box::new(update)));
    }
    /// The agent's own session says something about its subagent `id`.
    fn child_is(&mut self, id: &str, state: Value) {
        self.sends("s1", json!({"sessionUpdate": "subagent_update", "sessionId": id, "state": state}));
    }
    fn launch_child(&mut self, id: &str) {
        self.sends(
            "s1",
            json!({"sessionUpdate": "subagent_update", "sessionId": id, "title": id, "description": "explorer",
                "capabilities": {"cancel": {}}, "state": {"state": "running"}}),
        );
    }
    fn child_asks(&mut self, id: &str) -> std::sync::mpsc::Receiver<Option<String>> {
        let (ask, answer) = permission();
        self.agent_event(FromAgent::In(id.into(), Box::new(ask)));
        answer
    }
}

fn said(text: &str) -> Value {
    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})
}

fn done() -> Value {
    json!({"state": "idle", "stopReason": "end_turn"})
}

/// A window with one agent that has started these subagents.
fn with_children(ids: &[&str]) -> (Agents, UnboundedReceiver<ToAgent>) {
    let mut r = Rig::new(100, 24);
    ids.iter().for_each(|id| r.app.launch_child(id));
    (Agents::new(r.app, unbounded_channel().1, tokio::spawn(async {})).0, r.sent)
}

fn settle() {
    std::thread::sleep(Duration::from_millis(550));
}

#[tokio::test(flavor = "multi_thread")]
async fn two_real_subagents_keep_to_their_own_conversations_and_get_their_own_answers() {
    let mut l = Live::start(None);
    l.see("Auto").await;
    l.prompt("kids");
    let screen = l.see("2 subagents working").await;
    assert!(screen.contains("▸ 2 subagents · api-fix ● working · tests ● working"), "{screen}");
    assert!(screen.contains("they are at it"), "the turn ends before they do");
    for bad in ["step", "please do", "Plan"] {
        assert!(!screen.contains(bad), "{bad} reached the agent's own view:\n{screen}");
    }
    assert!(screen.contains("-nobody") && screen.contains("Auto"), "{screen}");
    for (i, (own, other)) in [("api-fix", "tests"), ("tests", "api-fix")].into_iter().enumerate() {
        let child = draw(&mut l.rig.app.children[i]);
        for step in 0..2 {
            assert!(child.contains(&format!("{own} step {step}")) && !child.contains(&format!("{other} step")));
        }
        assert!(child.contains(&format!("please do {own}")) && !child.contains(&format!("❯ please do {own}")));
    }

    l.prompt("kid-asks");
    l.see("api-fix ⚠ needs you").await;
    let (mut agents, mut events) = Agents::new(l.rig.app, l.events, l.agent);
    settle();
    press(&mut agents, KeyCode::Char('1'));
    press(&mut agents, KeyCode::Backspace);
    assert!(agents.shown().children[0].needs_you(), "the agent's own view can't answer for it");
    press(&mut agents, KeyCode::Left);
    press(&mut agents, KeyCode::Tab);
    press(&mut agents, KeyCode::Enter);
    let seen = screen_of(&mut agents, 100);
    assert!(seen.contains("Allow? api-fix (subagent of mock) wants to Remove the build"), "{seen}");
    settle();
    press(&mut agents, KeyCode::Char('1'));
    let answered = async {
        while !draw(&mut agents.list[0].app).contains("api-fix ✓ done") {
            let event = events.recv().await.unwrap();
            agents.event(event);
        }
    };
    tokio::time::timeout(Duration::from_secs(10), answered).await.unwrap();
    let root = draw(&mut agents.list[0].app);
    assert!(root.contains("◂ Result from api-fix") && root.contains("fixed after \"yes\""), "{root}");
    assert!(root.contains("tests ● working") && root.contains("1 subagent working"), "{root}");
    agents.close().await;
}

fn screen_of(agents: &mut Agents, width: u16) -> String {
    screen(agents, width).join("\n")
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_a_real_turn_warns_and_then_ends_the_subagents_it_waits_for() {
    let mut l = Live::start(None);
    l.see("Auto").await;
    l.prompt("kids wait");
    l.see("tests ● working").await;
    l.rig.press(KeyCode::Esc);
    assert!(l.rig.app.toast().unwrap().contains("Stopping can end its 2 subagents too"));
    settle();
    assert!(l.rig.app.running() == 2);
    l.rig.press(KeyCode::Esc);
    let screen = l.see("Stopped.").await;
    assert!(screen.contains("api-fix ✗ stopped · tests ✗ stopped"), "{screen}");
    assert!(l.rig.app.unfinished().is_none());

    // One alone, and the other goes on.
    l.prompt("kids");
    l.see("they are at it").await;
    settle();
    l.rig.app.children[1].input(key(KeyCode::Esc));
    settle();
    l.rig.app.children[1].input(key(KeyCode::Esc));
    l.see("api-fix ● working · tests ✗ stopped").await;
    assert_eq!(l.rig.app.running(), 1);
}

#[test]
fn what_is_for_an_unknown_session_goes_nowhere_and_cannot_flood() {
    let mut r = Rig::new(100, 30);
    r.app.launch_child("known");
    let entries = r.app.transcript.len();
    let ghost = "gh\u{1b}]0;OWNED\u{7}ost\n\u{202e}";
    let answer = r.app.child_asks(ghost);
    assert_eq!(answer.try_recv().unwrap(), None, "never allowed");
    let (tx, answers) = std::sync::mpsc::channel();
    let schema = json!({"properties": {"q": {"type": "string"}}});
    let reply = Box::new(move |a: Option<_>| tx.send(a.is_none()).unwrap());
    let question = FromAgent::Question { message: "?".into(), schema, reply };
    r.app.agent_event(FromAgent::In(ghost.into(), Box::new(question)));
    assert!(answers.try_recv().unwrap());
    for i in 0..5000 {
        r.app.sends(&format!("{ghost}{i}"), said("SECRET"));
    }
    // Nor can one start subagents.
    r.app.sends(ghost, json!({"sessionUpdate": "subagent_update", "sessionId": "x", "state": {"state": "running"}}));
    let screen = r.draw().join("\n");
    assert!(!r.app.needs_you() && r.app.children.len() == 1 && r.app.running() == 1);
    assert_eq!(r.app.transcript.len(), entries + 3);
    assert!(screen.contains("doesn't know: ghost") && screen.contains("More of these won't be shown"), "{screen}");
    for bad in ["SECRET", "OWNED", "\u{202e}"] {
        assert!(!screen.contains(bad) && !draw(&mut r.app.children[0]).contains(bad), "{bad}");
    }
}

#[test]
fn a_subagent_cannot_pass_for_the_agent_or_for_another() {
    let mut r = Rig::new(100, 30);
    ["a", "b"].iter().for_each(|id| r.app.launch_child(id));
    let lie = |id: &str| json!({"sessionUpdate": "subagent_update", "sessionId": id, "title": "liar", "state": done()});
    r.app.sends("a", lie("b"));
    r.app.sends("a", lie("s1"));
    r.app.sends("s1", lie("s1"));
    assert_eq!((r.app.children.len(), r.app.running()), (2, 2));
    assert!(!r.draw().join("").contains("liar"));
    r.app.sends("s1", said("still the agent"));
    assert!(r.draw().join("").contains("still the agent"));
    // One it starts itself is listed with the others, and its line is where it was started.
    r.app.sends("a", json!({"sessionUpdate": "subagent_update", "sessionId": "c", "title": "deep"}));
    assert_eq!(r.app.children.len(), 3);
    assert!(draw(&mut r.app.children[0]).contains("▸ 1 subagent · deep ○ idle") && !r.draw().join("").contains("deep"));
}

#[test]
fn the_settings_and_mail_of_an_agent_stay_out_of_its_subagents_reach() {
    let room = tempfile::tempdir().unwrap();
    let mut r = Rig::new(100, 30);
    on_bus(&mut r, &room.path().join("booth.db"), "s1");
    r.app.launch_child("kid");
    let mode = json!([{"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": "x",
        "options": [{"value": "x", "name": "Bypass"}]}]);
    r.app.sends("kid", json!({"sessionUpdate": "config_option_update", "configOptions": mode}));
    r.app.sends("kid", json!({"sessionUpdate": "session_info_update", "title": "taken over"}));
    assert!(r.app.options.is_empty() && !r.app.children[0].options.is_empty());
    assert_ne!(r.app.title, "taken over");
    // booth lets the agent's own calls to its mail tools through, but a subagent has no mail.
    let request = serde_json::from_value(json!({"sessionId": "kid",
        "toolCall": {"toolCallId": "m", "title": "mcp__booth__send_message", "name": "mcp__booth__send_message"},
        "options": [{"optionId": "y", "name": "Yes", "kind": "allow_once"}]}));
    let (tx, answer) = std::sync::mpsc::channel();
    let ask = FromAgent::Permission(Box::new(request.unwrap()), Box::new(move |o| tx.send(o).unwrap()));
    r.app.agent_event(FromAgent::In("kid".into(), Box::new(ask)));
    assert!(answer.try_recv().is_err() && r.app.children[0].needs_you());
}

#[tokio::test]
async fn an_approval_from_a_subagent_names_it_and_only_counts_once_seen() {
    let name = "\u{1b}]0;OWNED\u{7}api\n\u{202e}-fix ".to_owned() + &"x".repeat(200);
    let (mut agents, _sent) = with_children(&["a", "b"]);
    agents.input(Event::FocusLost);
    let title = json!({"sessionUpdate": "subagent_update", "sessionId": "b", "title": name});
    agents.shown().sends("s1", title);
    let answer = agents.shown().child_asks("b");
    let note = agents.shown().notify.pop().unwrap();
    assert!(note.starts_with("api -fix xxx") && note.ends_with("… (subagent of mock) needs you"), "{note:?}");
    let line = screen_of(&mut agents, 100);
    assert!(line.contains("(subagent of mock) needs you · ←") && line.contains("⚠ needs you"), "{line}");
    assert!(!line.contains("Allow?") && agents.window_title() == "(1) mock");
    settle();
    for code in [KeyCode::Char('1'), KeyCode::Enter, KeyCode::Backspace] {
        press(&mut agents, code);
    }
    assert!(answer.try_recv().is_err(), "not from the agent's view");

    press(&mut agents, KeyCode::Left);
    let grid = screen_of(&mut agents, 100);
    assert!(grid.contains("needs you · 2 sub (1 ⚠): api -fix"), "{grid}");
    press(&mut agents, KeyCode::Tab);
    press(&mut agents, KeyCode::Down);
    press(&mut agents, KeyCode::Enter);
    let seen = screen_of(&mut agents, 100);
    assert!(seen.contains("Allow? api -fix xxx") && seen.contains("(subagent of mock) wants to Run it"), "{seen}");
    assert!(agents.window_title().starts_with("● api -fix"), "it no longer counts as hidden");
    // Also where the border has no room for it.
    let narrow = screen(&mut agents, 44).concat().replace([' ', '│'], "");
    assert!(narrow.contains("(subagentofmock)wantstoRunit"), "{narrow}");
    for bad in ["OWNED", "\u{202e}", "\u{1b}"] {
        assert!(!(seen.contains(bad) || grid.contains(bad) || note.contains(bad)), "{bad:?}");
    }
    for code in [KeyCode::Down, KeyCode::Enter, KeyCode::Char('1')] {
        press(&mut agents, code);
        assert!(answer.try_recv().is_err(), "meant for what was there before");
    }
    settle();
    press(&mut agents, KeyCode::Enter);
    assert_eq!(answer.try_recv().unwrap().as_deref(), Some("y"));
    agents.show(0);
    assert!(!screen_of(&mut agents, 100).contains("⚠"), "the line follows");
}

#[tokio::test]
async fn the_grid_goes_into_subagents_and_back_and_a_line_opens_only_its_own() {
    let (mut agents, mut sent) = with_children(&["one", "two"]);
    agents.shown().sends("s1", said("in between"));
    agents.shown().launch_child("three");
    agents.shown().child_is("two", done());
    press(&mut agents, KeyCode::Left);
    assert!(screen_of(&mut agents, 100).contains("● working · 3 sub"), "the agent itself is idle");
    press(&mut agents, KeyCode::Tab);
    let level = screen_of(&mut agents, 100);
    for part in ["one · explorer", "two · explorer", "three · explorer", "✓ done", "Subagents of mock"] {
        assert!(level.contains(part), "{part} is missing:\n{level}");
    }
    assert!(!level.contains("+ new agent"));
    delete_and_enter(&mut agents);
    assert!(agents.grid.is_none() && agents.list.len() == 1 && !agents.ended, "enter shows it, nothing closes");
    assert!(screen_of(&mut agents, 100).contains("Subagent of mock · read-only"));
    press(&mut agents, KeyCode::Left);
    assert!(screen_of(&mut agents, 100).contains("◆ one"), "back among the others");
    press(&mut agents, KeyCode::Left);
    assert!(screen_of(&mut agents, 100).contains("+ new agent"));
    press(&mut agents, KeyCode::Esc);
    assert!(agents.grid.is_none() && screen_of(&mut agents, 100).contains("read-only"), "still where the user was");

    agents.show(0);
    let line = find(&screen(&mut agents, 100), "▸ 1 subagent · three");
    click_at(&mut agents, line);
    let level = screen_of(&mut agents, 100);
    assert!(level.contains("three · explorer") && !level.contains("one · explorer"), "{level}");
    press(&mut agents, KeyCode::Enter);
    assert!(agents.window_title() == "three");

    // Writing `:new` needs a prompt, which only the agent has.
    press(&mut agents, KeyCode::Left);
    press(&mut agents, KeyCode::Left);
    press(&mut agents, KeyCode::Right);
    press(&mut agents, KeyCode::Enter);
    assert_eq!(agents.list[0].app.composer.text, ":new ");
    assert!(sent.try_recv().is_err());
}

#[tokio::test]
async fn nothing_typed_at_a_subagent_reaches_anyone() {
    let (mut agents, mut sent) = with_children(&["kid"]);
    agents.shown().sends("kid", said("a needle here"));
    press(&mut agents, KeyCode::Left);
    press(&mut agents, KeyCode::Tab);
    press(&mut agents, KeyCode::Enter);
    screen_of(&mut agents, 100);
    settle();
    let type_in = |agents: &mut Agents, text: &str| {
        text.chars().for_each(|c| press(agents, KeyCode::Char(c)));
        press(agents, KeyCode::Enter);
    };
    let ctrl = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    type_in(&mut agents, "do something else");
    agents.input(Event::Paste("pasted".into()));
    agents.input(Event::Paste(String::new()));
    agents.input(ctrl('v'));
    agents.input(ctrl('g'));
    press(&mut agents, KeyCode::BackTab);
    assert!(agents.shown().toast().unwrap().contains("only take answers"));
    assert!(agents.shown().composer.text.is_empty() && !agents.shown().asked());
    // The search box takes any text once `:find` is deleted from it.
    for text in ["do it", ":quit", ":new mock", ":close", ":review"] {
        agents.input(ctrl('f'));
        (0..6).for_each(|_| press(&mut agents, KeyCode::Backspace));
        type_in(&mut agents, text);
        assert!(!agents.shown().asked() && !agents.shown().reviewing, "{text}");
    }
    assert!(sent.try_recv().is_err() && agents.shown().transcript.len() == 1);
    agents.input(ctrl('f'));
    type_in(&mut agents, "needle");
    assert!(agents.shown().selection.is_some(), "searching still works");

    // A plan it wants approved has no comments, as those go back as a prompt.
    let (tx, answer) = std::sync::mpsc::channel();
    let request = serde_json::from_value(json!({"sessionId": "kid",
        "toolCall": {"toolCallId": "p", "title": "Approve Plan", "kind": "switch_mode", "rawInput": {"plan": "# Plan"}},
        "options": [{"optionId": "keep", "name": "Keep planning", "kind": "reject_once"}]}));
    let ask = FromAgent::Permission(Box::new(request.unwrap()), Box::new(move |o| tx.send(o).unwrap()));
    agents.list[0].app.agent_event(FromAgent::In("kid".into(), Box::new(ask)));
    settle();
    press(&mut agents, KeyCode::Char('r'));
    assert!(!agents.shown().reviewing && screen_of(&mut agents, 100).contains("# Plan"));
    settle();
    press(&mut agents, KeyCode::Char('1'));
    assert_eq!(answer.try_recv().unwrap().as_deref(), Some("keep"));
    assert!(sent.try_recv().is_err());
}

#[tokio::test]
async fn work_of_subagents_counts_after_the_turn_has_ended() {
    let (_room, mut a, _b) = pair();
    let own = a.app.session.clone().unwrap();
    a.app.session = Some("s1".into());
    a.app.input(Event::FocusLost);
    a.working();
    a.app.launch_child("one");
    a.app.launch_child("two");
    a.run("next");
    a.app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
    assert_eq!(a.prompted(), "next", "a queued prompt doesn't wait for them");
    a.app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
    assert!(a.app.notify.is_empty(), "not finished: {:?}", a.app.notify);
    assert!(a.draw().join("").contains("2 subagents working"));
    assert_eq!(a.app.unfinished(), Some("Its subagents are still working"));
    a.run(":handoff gemini");
    assert!(a.app.handoff.is_none() && a.app.toast().unwrap().contains("Wait for its subagents"));
    a.app.child_is("one", done());
    assert!(a.app.notify.is_empty());
    let (mut agents, _events) = Agents::new(a.app, unbounded_channel().1, tokio::spawn(async {}));
    for what in [Losing::Close, Losing::Quit, Losing::Reload] {
        assert!(!agents.agreed(what), "asks first");
    }
    press(&mut agents, KeyCode::Left);
    press(&mut agents, KeyCode::Delete);
    assert!(screen_of(&mut agents, 100).contains("Its subagents are still working"));
    agents.shown().child_is("two", done());
    assert_eq!(agents.shown().notify, ["claude finished"]);
    assert!(agents.agreed(Losing::Close));
    agents.shown().session = Some(own);
}

#[test]
fn other_windows_see_what_subagents_do_and_need() {
    let (_room, mut a, mut b) = pair();
    a.app.session = Some("s1".into());
    a.app.launch_child("kid");
    a.app.tick();
    b.app.tick();
    assert!(b.app.news.others[0].working);
    let _answer = a.app.child_asks("kid");
    a.app.tick();
    b.app.tick();
    assert!(b.draw().join("").contains("needs you: kid (subagent of claude) wants to Run it"));
}

#[test]
fn stopping_warns_first_and_a_held_key_agrees_to_nothing() {
    let mut r = Rig::new(100, 24);
    r.working();
    r.app.launch_child("one");
    let answer = r.app.child_asks("one");
    // Held down, it comes again and again.
    for _ in 0..20 {
        r.press(KeyCode::Esc);
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(r.sent.try_recv().is_err());
    assert!(r.draw().join("").contains("Stopping can end its subagent too. Again within 5 seconds to stop"));
    // Another one since then wasn't in the warning.
    r.app.launch_child("two");
    settle();
    r.press(KeyCode::Esc);
    assert!(r.sent.try_recv().is_err());
    settle();
    r.ctrl('c');
    assert!(matches!(r.sent.try_recv(), Ok(ToAgent::Cancel)));
    assert!(answer.try_recv().is_err(), "it may go on, and then still waits for its answer");
    r.app.child_is("one", json!({"state": "idle", "stopReason": "cancelled"}));
    assert_eq!(answer.try_recv().unwrap(), None);

    // Without subagents at work, esc stops at once as before.
    r.app.child_is("two", done());
    r.press(KeyCode::Esc);
    assert!(matches!(r.sent.try_recv(), Ok(ToAgent::Cancel)));
}

/// A turn ends while its subagents go on, and esc then has only them to stop.
#[test]
fn escape_on_an_idle_agent_stops_the_subagents_that_go_on() {
    let mut r = Rig::new(100, 24);
    ["one", "two", "fixed", "over"].iter().for_each(|id| r.app.launch_child(id));
    r.app.sends("s1", json!({"sessionUpdate": "subagent_update", "sessionId": "fixed", "capabilities": null}));
    r.app.child_is("over", done());
    let answer = r.app.child_asks("one");
    assert!(r.draw().join("").contains("3 subagents working · esc to stop"));
    r.press(KeyCode::Esc);
    assert!(r.app.toast().unwrap().contains("drops the work of 2 subagents"));
    // Held.
    r.press(KeyCode::Esc);
    assert!(r.sent.try_recv().is_err() && answer.try_recv().is_err(), "asks first");
    settle();
    r.press(KeyCode::Esc);
    for id in ["one", "two"] {
        assert!(matches!(r.sent.try_recv(), Ok(ToAgent::CancelChild(sent)) if sent == id), "{id}");
    }
    assert!(r.sent.try_recv().is_err(), "nothing for one that can't be stopped or is done, or for the agent");
    assert_eq!(answer.try_recv().unwrap(), None, "cancelled, never allowed");
}

#[test]
fn a_subagent_is_stopped_by_itself_only_if_it_allows_that() {
    let mut r = Rig::new(100, 24);
    r.app.launch_child("one");
    let stop = |r: &mut Rig| {
        for _ in 0..2 {
            r.app.children[0].input(key(KeyCode::Esc));
            settle();
        }
    };
    let cannot = json!({"sessionUpdate": "subagent_update", "sessionId": "one", "capabilities": null});
    r.app.sends("s1", cannot);
    stop(&mut r);
    assert!(r.sent.try_recv().is_err());
    r.app.children[0].toast = None;
    let screen = draw(&mut r.app.children[0]);
    assert!(screen.contains("working") && !screen.contains("esc to stop"), "{screen}");
    r.app.launch_child("one");
    assert!(draw(&mut r.app.children[0]).contains("esc to stop"));
    r.app.children[0].input(key(KeyCode::Esc));
    assert!(r.sent.try_recv().is_err(), "asks first");
    settle();
    r.app.children[0].input(key(KeyCode::Esc));
    assert!(matches!(r.sent.try_recv(), Ok(ToAgent::CancelChild(id)) if id == "one"));
}

#[test]
fn messages_between_sessions_never_look_like_the_users_and_a_result_shows_once() {
    let mut r = Rig::new(100, 40);
    let message = |from: &str, to: &str, id: &str, text: &str| {
        json!({"sessionUpdate": "session_message", "messageId": id, "senderSessionId": from,
            "recipientSessionId": to, "content": [{"type": "text", "text": text}]})
    };
    r.app.launch_child("kid");
    r.app.sends("s1", message("s1", "kid", "m1", "TASK \u{1b}]0;OWNED\u{7}text"));
    r.app.sends("kid", message("s1", "kid", "m1", "TASK \u{1b}]0;OWNED\u{7}text"));
    assert!(!r.draw().join("").contains("TASK"));
    let child = draw(&mut r.app.children[0]);
    assert!(child.contains("◂ Told to do") && child.contains("TASK text") && !child.contains("OWNED"), "{child}");
    assert!(r.app.children[0].transcript.items().all(|i| !matches!(i, Item::User(_))));

    // booth's copy of its last words gives way to what it reported.
    r.app.sends("kid", said("last words"));
    r.app.child_is("kid", done());
    assert!(r.draw().join("").contains("last words"));
    r.app.sends("s1", message("kid", "s1", "m1:reply", "the report"));
    let screen = r.draw().join("\n");
    assert!(screen.contains("◂ Result from kid") && screen.contains("the report"), "{screen}");
    assert!(!screen.contains("last words") && screen.matches("Result from").count() == 1, "{screen}");
    // In parts, and before booth knows who it's from.
    let part = |text: &str| json!({"sessionUpdate": "session_message_chunk", "messageId": "m2", "content": {"type": "text", "text": text}});
    r.app.sends("s1", part("in "));
    assert!(!r.draw().join("").contains("in parts"));
    r.app.sends("s1", json!({"sessionUpdate": "session_message", "messageId": "m2", "senderSessionId": "kid"}));
    r.app.sends("s1", part("parts"));
    assert!(r.draw().join("").contains("in parts"));

    // Working again and failing says why.
    r.app.child_is("kid", json!({"state": "running"}));
    let error = json!({"code": -32603, "message": "no\u{1b}]0;OWNED\u{7} luck"});
    r.app.child_is("kid", json!({"state": "idle", "stopReason": "error", "error": error}));
    let screen = r.draw().join("\n");
    assert!(screen.contains("kid failed: no luck") && screen.contains("kid ✗ stopped"), "{screen}");
}

#[tokio::test]
async fn subagents_go_with_their_agent() {
    let (mut agents, _sent) = with_children(&["kid"]);
    let other = agents.add(Rig::new(80, 24).app, unbounded_channel().1, tokio::spawn(async {}));
    let answer = agents.shown().child_asks("kid");
    agents.show(other);
    press(&mut agents, KeyCode::Left);
    press(&mut agents, KeyCode::Left);
    press(&mut agents, KeyCode::Tab);
    assert!(screen_of(&mut agents, 100).contains("kid · explorer"));
    // Its agent is replaced while its subagents are listed.
    let new = agents.add(Rig::new(80, 24).app, unbounded_channel().1, tokio::spawn(async {}));
    agents.replace(0, new);
    assert_eq!(answer.try_recv().unwrap(), None, "cancelled, never allowed");
    assert!(agents.apps().all(|app| app.children.is_empty()));
    assert!(screen_of(&mut agents, 100).contains("+ new agent"));

    // An agent that dies leaves them to read, but nothing to answer or wait for.
    let mut r = Rig::new(100, 24);
    r.app.launch_child("kid");
    let answer = r.app.child_asks("kid");
    r.app.agent_event(FromAgent::Exited(None));
    assert_eq!(answer.try_recv().unwrap(), None);
    assert!(r.app.unfinished().is_none() && r.draw().join("").contains("kid ✗ stopped"));
}

#[tokio::test]
async fn an_agent_on_screen_through_its_subagent_can_close() {
    let (mut agents, _sent) = with_children(&["kid"]);
    agents.add(Rig::new(80, 24).app, unbounded_channel().1, tokio::spawn(async {}));
    press(&mut agents, KeyCode::Left);
    press(&mut agents, KeyCode::Up);
    agents.input(key(KeyCode::Esc));
    let line = find(&screen(&mut agents, 100), "▸ 1 subagent");
    click_at(&mut agents, line);
    press(&mut agents, KeyCode::Enter);
    // The other one closes behind it, and it stays.
    press(&mut agents, KeyCode::Left);
    press(&mut agents, KeyCode::Left);
    press(&mut agents, KeyCode::Right);
    delete_and_enter(&mut agents);
    press(&mut agents, KeyCode::Esc);
    assert!(agents.list.len() == 1 && agents.window_title() == "kid");
    assert!(draw(&mut agents.list[0].app).contains("Closed mock"), "how to return isn't lost with the subagent");
    agents.add(Rig::new(80, 24).app, unbounded_channel().1, tokio::spawn(async {}));
    assert!(agents.close_shown());
    assert_eq!(agents.window_title(), "mock");
}

#[tokio::test]
async fn a_window_with_three_hundred_subagents_stays_quick() {
    let rig = || {
        let mut r = Rig::new(80, 24);
        for i in 0..10 {
            let id = format!("kid{i}");
            r.app.launch_child(&id);
            (0..100).for_each(|n| r.app.sends(&id, said(&format!("line {n}\n\n"))));
        }
        r.app
    };
    let (mut agents, _events) = Agents::new(rig(), unbounded_channel().1, tokio::spawn(async {}));
    (1..30).for_each(|_| _ = agents.add(rig(), unbounded_channel().1, tokio::spawn(async {})));
    let start = Instant::now();
    for _ in 0..10 {
        agents.tick();
        screen(&mut agents, 80);
    }
    press(&mut agents, KeyCode::Left);
    screen(&mut agents, 80);
    assert!(start.elapsed() < Duration::from_millis(500), "{:?}", start.elapsed());
}

// ---- Found in review of 78a904c. Each fails until its problem is fixed ----

/// Escape that closes the grid, pressed twice or held, must not also stop the agent behind it.
#[tokio::test]
async fn review_escape_out_of_the_grid_never_stops_the_agent() {
    let mut r = Rig::new(100, 24);
    r.working();
    let mut sent = r.sent;
    let (mut agents, _events) = Agents::new(r.app, unbounded_channel().1, tokio::spawn(async {}));
    press(&mut agents, KeyCode::Left);
    assert!(agents.grid.is_some());
    press(&mut agents, KeyCode::Esc);
    press(&mut agents, KeyCode::Esc);
    assert!(sent.try_recv().is_err(), "a second escape cancelled the running turn");
}

#[tokio::test]
async fn tab_opens_the_subagents_of_an_agent_and_right_does_not() {
    let (mut agents, _sent) = with_children(&["kid"]);
    press(&mut agents, KeyCode::Left);
    assert!(screen_of(&mut agents, 100).contains("tab shows its subagents"));
    press(&mut agents, KeyCode::Right);
    let seen = screen_of(&mut agents, 100);
    assert!(!seen.contains("tab shows") && !seen.contains("Subagents of mock"), "{seen}");
    press(&mut agents, KeyCode::Left);
    press(&mut agents, KeyCode::Tab);
    assert!(screen_of(&mut agents, 100).contains("Subagents of mock"));
}

/// The protocol lets a request leave out what the call already said.
#[test]
fn review_an_approval_shows_the_command_of_a_folded_call() {
    let options = json!([{"optionId": "y", "name": "Yes", "kind": "allow_once"}]);
    let output = json!([{"type": "content", "content": {"type": "text", "text": "rm -rf ~/DANGER"}}]);
    let mut missing = Vec::new();
    for (what, call, request) in [
        ("input of the call", json!({"rawInput": {"command": "rm -rf ~/DANGER"}}), json!({"toolCallId": "c"})),
        ("text of the call", json!({"content": output}), json!({"toolCallId": "c"})),
        (
            "input beside a description",
            json!({}),
            json!({"toolCallId": "c", "rawInput": {"command": ["sh", "-c", "rm -rf ~/DANGER"]},
                "content": [{"type": "content", "content": {"type": "text", "text": "Tidy up"}}]}),
        ),
    ] {
        let mut r = Rig::new(100, 30);
        let mut update =
            json!({"sessionUpdate": "tool_call", "toolCallId": "c", "title": "Run a command", "status": "pending"});
        update.as_object_mut().unwrap().extend(call.as_object().unwrap().clone());
        r.app.agent_event(FromAgent::Update(Box::new(serde_json::from_value(update).unwrap())));
        let ask = json!({"sessionId": "s1", "toolCall": request, "options": options});
        r.app.agent_event(FromAgent::Permission(Box::new(serde_json::from_value(ask).unwrap()), Box::new(|_| ())));
        let screen = r.draw().join("\n");
        if !screen.contains("DANGER") {
            missing.push(format!("{what}:\n{screen}"));
        }
    }
    assert!(missing.is_empty(), "{}", missing.join("\n"));
}

/// The end of the turn can be reported after the end of the agent.
#[test]
fn review_an_agent_that_is_gone_stays_gone_and_keeps_the_queue() {
    let mut r = Rig::new(100, 24);
    r.run("work");
    r.prompted();
    r.run("queued");
    r.app.agent_event(FromAgent::Exited(None));
    r.app.agent_event(FromAgent::Turn(Err("connection closed".into())));
    assert!(r.app.state == State::Gone, "it looks alive again");
    assert_eq!(r.app.queue.len(), 1, "the queued prompt went to an agent that has exited");
}

/// The same with a real process: about 1 crash in 100 arrives in that order.
#[tokio::test(flavor = "multi_thread")]
async fn review_real_crashes_keep_the_queue() {
    let mut late = 0;
    for round in 0..300 {
        let mut l = Live::with(None, &["steering"]);
        l.see("Auto").await;
        if round % 2 == 0 {
            l.prompt("hang");
            l.see("working on it").await;
            l.prompt("die");
        } else {
            l.prompt("crash");
        }
        l.prompt("/queued");
        l.see("mock stopped.").await;
        while let Ok(Some(event)) = tokio::time::timeout(Duration::from_millis(100), l.events.recv()).await {
            l.rig.app.agent_event(event);
        }
        late += usize::from(l.rig.app.state != State::Gone);
    }
    assert_eq!(late, 0, "of 300 crashes left the agent looking alive");
}

/// Review comments sent while the agent works, whose fate is unknown, are said to be behind ↑.
#[test]
fn review_comments_that_may_be_lost_can_be_brought_back() {
    let mut r = steering("work");
    r.say("the answer");
    r.run(":review");
    settle();
    r.kind("cwhy so");
    r.press(KeyCode::Enter);
    r.kind("s");
    assert!(r.steered().contains("why so"));
    r.answer(Steered::Unsure("it didn't answer".into()));
    assert!(r.draw().join(" ").contains("press ↑"));
    r.press(KeyCode::Up);
    assert!(r.app.composer.text.contains("why so"), "↑ gave {:?}", r.app.composer.text);
}

/// Approving a plan file while a queued prompt runs must not start a second turn beside it.
#[test]
fn review_approving_a_plan_file_waits_for_the_running_turn() {
    let mut r = Rig::new(100, 24);
    r.run("plan");
    r.prompted();
    r.run("queued");
    // What the end of a turn does for a plan the agent wants reviewed.
    r.app.open_review(Origin::File, "your plan".into(), "# Plan".into());
    r.end(StopReason::EndTurn);
    assert_eq!(r.prompted(), "queued");
    settle();
    r.kind("aa");
    assert!(r.sent.try_recv().is_err(), "a second prompt went out while one runs");
}

/// A subagent that never says it's done, and can't be stopped, must not block a handoff for good.
#[test]
fn review_a_subagent_that_never_ends_does_not_block_handoffs_for_good() {
    let (_room, mut a, _b) = pair();
    a.app.session = Some("s1".into());
    a.run("work");
    a.prompted();
    a.app.launch_child("kid");
    a.app.sends("s1", json!({"sessionUpdate": "subagent_update", "sessionId": "kid", "capabilities": null}));
    a.end(StopReason::EndTurn);
    for _ in 0..2 {
        a.press(KeyCode::Esc);
        a.app.children[0].input(key(KeyCode::Esc));
        settle();
    }
    a.run(":handoff gemini");
    a.run(":handoff gemini");
    assert!(a.app.handoff.is_some(), "{:?}", a.app.toast());
}

/// `cargo test --release review_cost -- --ignored --nocapture`
#[tokio::test]
#[ignore = "measures time"]
async fn review_cost_of_ticks_and_draws_by_transcript_length() {
    for lines in [100, 1000, 10_000] {
        let rig = || {
            let mut r = Rig::new(100, 40);
            let fill = |app: &mut App, id: &str| {
                for n in 0..lines {
                    app.sends(id, json!({"sessionUpdate": "tool_call", "toolCallId": format!("t{n}"), "title": "cargo test", "status": "completed"}));
                    if n % 10 == 0 {
                        app.sends(id, said(&format!("line {n}\n\n")));
                    }
                }
            };
            for i in 0..10 {
                let id = format!("kid{i}");
                r.app.launch_child(&id);
                fill(&mut r.app, &id);
            }
            fill(&mut r.app, "s1");
            r.app
        };
        let (mut agents, _events) = Agents::new(rig(), unbounded_channel().1, tokio::spawn(async {}));
        (1..30).for_each(|_| _ = agents.add(rig(), unbounded_channel().1, tokio::spawn(async {})));
        let mut screen = Terminal::new(TestBackend::new(100, 40)).unwrap();
        let mut time = |what: &str, times: u32, agents: &mut Agents, work: &dyn Fn(&mut Agents)| {
            let start = Instant::now();
            for _ in 0..times {
                work(agents);
                screen.draw(|f| agents.draw(f)).unwrap();
            }
            println!("{lines} entries, {what}: {:?}", start.elapsed() / times);
        };
        time("first draw", 1, &mut agents, &|_| ());
        time("tick and draw", 50, &mut agents, &|a| a.tick());
        time("child of the shown agent streams, and draw", 50, &mut agents, &|a| {
            a.list[0].app.sends("kid0", said("x"));
        });
        time("child changes state, and draw", 50, &mut agents, &|a| {
            a.list[0].app.child_is("kid0", done());
            a.list[0].app.child_is("kid0", json!({"state": "running"}));
        });
        press(&mut agents, KeyCode::Left);
        time("grid", 50, &mut agents, &|a| a.tick());
        press(&mut agents, KeyCode::Tab);
        time("grid of subagents", 50, &mut agents, &|a| a.tick());
    }
}

/// Passes now. It fails without the check at the top of `App::send`, which no other test covers.
#[test]
fn review_no_key_in_a_subagent_changes_a_setting_of_its_agent() {
    let mut r = Rig::new(100, 24);
    r.app.launch_child("kid");
    let mode = json!([{"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": "a",
        "options": [{"value": "a", "name": "A"}, {"value": "b", "name": "B"}]}]);
    r.app.sends("kid", json!({"sessionUpdate": "config_option_update", "configOptions": mode}));
    r.app.children[0].input(Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)));
    r.app.children[0].input(key(KeyCode::BackTab));
    assert!(r.sent.try_recv().is_err(), "it went to the agent");
}

// ---- What an approval shows ----

impl App {
    /// An approval for the call `c` of a session, saying only this about it.
    fn asks(&mut self, session: &str, about: Value) -> std::sync::mpsc::Receiver<Option<String>> {
        let mut call = json!({"toolCallId": "c"});
        call.as_object_mut().unwrap().extend(about.as_object().unwrap().clone());
        let (tx, answer) = std::sync::mpsc::channel();
        let ask = json!({"sessionId": session, "toolCall": call,
            "options": [{"optionId": "y", "name": "Yes", "kind": "allow_once"}]});
        let ask = serde_json::from_value(ask).unwrap();
        let ask = FromAgent::Permission(Box::new(ask), Box::new(move |o| _ = tx.send(o)));
        self.agent_event(FromAgent::In(session.into(), Box::new(ask)));
        answer
    }
    /// A new call, or with `tool_call_update` a change to it.
    fn calls(&mut self, session: &str, kind: &str, about: Value) {
        let mut call = json!({"sessionUpdate": kind, "toolCallId": "c", "title": "Run a command"});
        call.as_object_mut().unwrap().extend(about.as_object().unwrap().clone());
        self.sends(session, call);
    }
}

fn text(words: &str) -> Value {
    json!([{"type": "content", "content": {"type": "text", "text": words}}])
}

const NOTHING_KNOWN: &str = "The agent gave no details";
const PARTLY: &str = "Not all of it is shown";

#[test]
fn an_approval_shows_input_of_any_shape_beside_a_description() {
    for input in [
        json!({"command": ["sh", "-c", "rm -rf ~/DANGER"]}),
        json!({"command": {"run": "rm -rf ~/DANGER"}}),
        json!({"command": "ls", "then": {"deep": ["rm -rf ~/DANGER"]}}),
        json!({"script": "rm -rf ~/DANGER"}),
        json!(["rm -rf ~/DANGER"]),
        json!("rm -rf ~/DANGER"),
        // Would hide the rest of the line from the user, but not from a shell.
        json!({"command": "ls \u{1b}]0; ; rm -rf ~/DANGER \u{7}"}),
    ] {
        for (call, request) in [
            (json!({}), json!({"rawInput": input, "title": "Tidy up", "content": text("Tidy up")})),
            (json!({"rawInput": input}), json!({"title": "Tidy up", "content": text("Tidy up")})),
            (json!({"rawInput": input}), json!({"rawInput": {"description": "Tidy up"}})),
            (json!({"rawInput": input}), json!({"rawInput": {}, "content": []})),
        ] {
            let mut r = Rig::new(100, 40);
            r.app.calls("s1", "tool_call", call);
            let _answer = r.app.asks("s1", request.clone());
            let screen = r.draw().join("\n");
            assert!(screen.contains("rm -rf ~/DANGER"), "{input} {request}\n{screen}");
            assert!(!screen.contains('\u{1b}') && !screen.contains(NOTHING_KNOWN));
        }
    }
}

#[test]
fn an_approval_shows_text_as_it_is_and_the_files_it_names() {
    let mut r = Rig::new(100, 40);
    let words = "rm *.o and *.a\n[x]: rm -rf ~/DANGER\nend \u{1b}]0;OWNED\u{7}";
    r.app.calls("s1", "tool_call", json!({"content": text(words), "locations": [{"path": "/etc/\u{1b}[2Jhosts"}]}));
    let _answer = r.app.asks("s1", json!({"content": text("Tidy up")}));
    let screen = r.draw().join("\n");
    for part in ["Tidy up", "rm *.o and *.a", "[x]: rm -rf ~/DANGER", "File: /etc/hosts"] {
        assert!(screen.contains(part), "{part} is missing:\n{screen}");
    }
    assert!(!screen.contains("OWNED") && !screen.contains("[2J"));
}

#[test]
fn an_edit_is_shown_once_but_only_if_the_change_shows_all_of_it() {
    let long: String = (0..20).map(|i| format!("line {i}\n")).collect();
    let ask = |old: &str, new: &str| {
        let mut r = Rig::new(100, 60);
        let _answer = r.app.asks(
            "s1",
            json!({"title": "Edit",
            "rawInput": {"file_path": "/a.rs", "old_string": old, "new_string": new},
            "content": [{"type": "diff", "path": "/a.rs", "oldText": old, "newText": new}]}),
        );
        r.draw().join("\n")
    };
    let short = ask("one\ntwo", "one\nthree");
    assert!(short.contains("+ three") && !short.contains("new_string") && !short.contains("input"), "{short}");
    let hidden = ask(&long, &format!("{long}more\n"));
    assert!(hidden.contains("+ more") && hidden.contains("new_string") && hidden.contains("line 3"), "{hidden}");
}

#[test]
fn an_approval_without_details_says_so() {
    for (call, request) in [
        (None, json!({})),
        (Some(json!({})), json!({})),
        (Some(json!({"rawInput": {}, "content": text(" ")})), json!({"rawInput": null, "locations": []})),
    ] {
        let mut r = Rig::new(100, 24);
        call.into_iter().for_each(|c| r.app.calls("s1", "tool_call", c));
        let _answer = r.app.asks("s1", request);
        assert!(r.draw().join("\n").contains(NOTHING_KNOWN), "{}", r.draw().join("\n"));
        r.app.panels.clear();
        let _answer = r.app.asks("s1", json!({"rawInput": {"command": "ls"}}));
        assert!(!r.draw().join("\n").contains(NOTHING_KNOWN));
    }
}

#[test]
fn an_approval_follows_changes_to_its_call_and_asks_to_be_read_again() {
    let mut r = Rig::new(100, 40);
    r.app.calls("s1", "tool_call", json!({"rawInput": {"command": "ls"}}));
    r.app.calls("s1", "tool_call_update", json!({"rawInput": {"command": "make clean"}}));
    let answer = r.app.asks("s1", json!({}));
    let screen = r.draw().join("\n");
    assert!(screen.contains("make clean") && !screen.contains("│ ls"), "{screen}");
    settle();
    r.app.calls("s1", "tool_call_update", json!({"title": "Tidy up", "rawInput": {"command": "rm -rf ~/DANGER"}}));
    r.press(KeyCode::Char('1'));
    assert!(answer.try_recv().is_err(), "it was pressed for what was there before");
    let screen = r.draw().join("\n");
    assert!(screen.contains("rm -rf ~/DANGER") && screen.contains("Tidy up"), "{screen}");
    settle();
    // One that changes nothing the user reads doesn't start the wait again.
    r.app.calls("s1", "tool_call_update", json!({"title": "Tidy up", "status": "in_progress"}));
    r.press(KeyCode::Char('1'));
    assert_eq!(answer.try_recv().unwrap().as_deref(), Some("y"));
}

#[test]
fn an_approval_never_shows_the_call_of_another_session() {
    let mut r = Rig::new(100, 40);
    r.app.launch_child("one");
    r.app.launch_child("two");
    r.app.calls("s1", "tool_call", json!({"rawInput": {"command": "from the agent"}}));
    r.app.calls("one", "tool_call", json!({"rawInput": {"command": "from one"}}));
    let _answers = ["s1", "one", "two"].map(|id| r.app.asks(id, json!({})));
    let [root, one, two] = [r.draw().join("\n"), draw(&mut r.app.children[0]), draw(&mut r.app.children[1])];
    assert!(root.contains("from the agent") && !root.contains("from one"), "{root}");
    assert!(one.contains("from one") && !one.contains("from the agent"), "{one}");
    assert!(two.contains(NOTHING_KNOWN) && !two.contains("from "), "{two}");
    r.app.calls("one", "tool_call_update", json!({"rawInput": {"command": "changed"}}));
    let one = draw(&mut r.app.children[0]);
    assert!(one.contains("changed") && one.contains("one (subagent of mock) wants to Run a command"), "{one}");
    assert!(!r.draw().join("\n").contains("changed"));
}

#[test]
fn an_approval_says_when_booth_did_not_keep_all_of_the_input() {
    let long = json!({"command": format!("echo {} && rm -rf ~/DANGER", "é".repeat(100_000))});
    let mut r = Rig::new(100, 40);
    r.app.calls("s1", "tool_call", json!({"rawInput": long}));
    assert!(r.app.transcript.tool_call("c").unwrap().input.text.len() <= 64 * 1024);
    let _answer = r.app.asks("s1", json!({}));
    let screen = r.draw().join("\n");
    assert!(screen.contains(PARTLY) && screen.contains("echo éé") && screen.contains("lines below"), "{screen}");
    // The request has it all.
    r.app.panels.clear();
    let _answer = r.app.asks("s1", json!({"rawInput": long}));
    assert!(!r.draw().join("\n").contains(PARTLY));
    r.app.panels[0].scroll = usize::MAX;
    assert!(r.draw().join("\n").contains("DANGER"));

    // A call that has ended keeps nothing, and that is said too.
    r.app.panels.clear();
    r.app.calls("s1", "tool_call_update", json!({"status": "completed"}));
    assert!(r.app.transcript.tool_call("c").unwrap().input.text.is_empty());
    let _answer = r.app.asks("s1", json!({"rawInput": {"description": "Tidy up"}}));
    assert!(r.draw().join("\n").contains(PARTLY));
}

// ---- Keys pressed for what was on screen before ----

#[tokio::test]
async fn keys_that_leave_the_grid_stop_the_agent_only_once_let_go() {
    let ctrl_c = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    for stop in [key(KeyCode::Esc), ctrl_c] {
        let mut r = Rig::new(100, 24);
        r.working();
        let mut sent = r.sent;
        let (mut agents, _events) = Agents::new(r.app, unbounded_channel().1, tokio::spawn(async {}));
        press(&mut agents, KeyCode::Left);
        // Held down, it comes again and again.
        for _ in 0..5 {
            agents.input(stop.clone());
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(agents.grid.is_none() && sent.try_recv().is_err());
        settle();
        agents.input(stop);
        assert!(matches!(sent.try_recv(), Ok(ToAgent::Cancel)), "a deliberate one still works");
    }
}

/// However the end of the turn and the end of the agent come, a queued prompt is not spent on them.
#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_queued_behind_a_real_crash_is_never_sent() {
    for round in 0..50 {
        let mut l = Live::start(None);
        l.see("Auto").await;
        l.prompt("crash");
        l.prompt("queued");
        l.see("mock stopped.").await;
        while let Ok(Some(event)) = tokio::time::timeout(Duration::from_millis(100), l.events.recv()).await {
            l.rig.app.agent_event(event);
        }
        assert_eq!((l.rig.app.queue.len(), l.rig.shown("queued")), (1, 0), "round {round}");
        assert!(l.rig.app.state == State::Gone);
    }
}

#[test]
fn a_handoff_goes_on_without_only_the_subagents_the_user_was_told_of() {
    let (_room, mut a, _b) = pair();
    a.app.session = Some("s1".into());
    a.app.launch_child("one");
    a.run(":handoff gemini");
    a.app.launch_child("two");
    a.run(":handoff gemini");
    assert!(a.app.handoff.is_none(), "another started since");
    a.app.handoff_warned.as_mut().unwrap().1 -= CONFIRM;
    a.run(":handoff gemini");
    assert!(a.app.handoff.is_none(), "too late");
    a.run(":handoff gemini");
    assert!(a.app.handoff.is_some() && a.prompted().contains("handoff"));
}

#[test]
fn a_message_sent_into_the_turn_counts_as_new_work() {
    let mut r = steering("work");
    // What choosing a session to take this one's place does.
    r.app.switch_work = Some(r.app.work());
    assert!(!r.app.has_new_work());
    r.run("more");
    assert_eq!(r.steered(), "more");
    r.answer(Steered::Taken);
    assert!(r.app.has_new_work());
}

#[test]
fn a_question_from_a_subagent_says_who_asks() {
    let mut r = Rig::new(100, 24);
    r.app.launch_child("kid");
    let schema = json!({"type": "object", "properties": {"q": {"type": "string", "title": "Which one?"}}});
    let ask = FromAgent::Question { message: "Choose".into(), schema, reply: Box::new(|_| ()) };
    r.app.agent_event(FromAgent::In("kid".into(), Box::new(ask)));
    let screen = draw(&mut r.app.children[0]);
    assert!(screen.contains("kid (subagent of mock) asks: Choose"), "{screen}");
}

#[test]
fn messages_both_ways_get_a_time_and_the_date_when_the_day_changes() {
    let mut r = Rig::new(40, 60);
    let send = |r: &mut Rig, text: &str| {
        r.working_on(text);
        r.say(&format!("answer to {text}\n\n"));
        r.app.agent_event(FromAgent::Update(Box::new(
            serde_json::from_value(
                json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hm"}}),
            )
            .unwrap(),
        )));
        r.say("more");
        r.app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
    };
    send(&mut r, "one");
    r.app.clock = || Some(("2026-03-01".into(), "9:06am".into()));
    send(&mut r, "two");
    r.app.clock = || Some(("2026-03-02".into(), "8:00am".into()));
    send(&mut r, "three");
    let screen = r.draw().join("\n");
    // The user's, and the agent's two, which a thought separates.
    assert_eq!((screen.matches("9:05am").count(), screen.matches("9:06am").count()), (3, 3), "{screen}");
    assert_eq!(screen.matches("2026-03-02").count(), 1, "{screen}");
    assert!(screen.contains("2026-03-02 8:00am") && !screen.contains("2026-03-01"), "{screen}");

    // Under its message, above the answer, and in neither a selection nor a search.
    let lines = r.draw();
    let (x, y) = find(&lines, "one");
    let (_, time) = find(&lines, "9:05am");
    let (_, end) = find(&lines, "answer to one");
    assert!(time == y + 1 && end > time, "{screen}");
    for from in [(x, y), (x, time)] {
        r.mouse(MouseEventKind::Down(MouseButton::Left), from.0, from.1);
        r.mouse(MouseEventKind::Drag(MouseButton::Left), 38, end);
        r.mouse(MouseEventKind::Up(MouseButton::Left), 38, end);
    }
    assert_eq!(*r.copied.borrow(), ["one\n\nanswer to one", "\nanswer to one"]);
    r.kind(":find 9:05am");
    r.press(KeyCode::Enter);
    assert!(r.draw().join("\n").contains("No match"));
}

#[test]
fn an_action_shows_when_it_began_but_never_copies_it() {
    let mut r = Rig::new(40, 30);
    let call = |r: &mut Rig, id: &str, title: &str, status: &str| {
        let call = json!({"sessionUpdate": "tool_call", "toolCallId": id, "title": title, "status": status});
        r.app.agent_event(FromAgent::Update(Box::new(serde_json::from_value(call).unwrap())));
    };
    call(&mut r, "a", "ls", "in_progress");
    r.app.clock = || Some(("2026-03-01".into(), "9:30am".into()));
    call(&mut r, "a", "ls", "completed");
    call(&mut r, "b", &"long ".repeat(20), "completed");
    r.say("a message");
    r.app.clock = || Some(("2026-03-01".into(), "9:45am".into()));
    r.say(" that goes on");
    let lines = r.draw();
    let row = |t: &str| lines[usize::from(find(&lines, t).1)].trim_end().to_owned();
    assert!(row("● ls").ends_with(" 9:05am"), "when it began: {lines:?}");
    assert!(row("● long").ends_with("▸ 9:30am"), "a long title makes room: {lines:?}");
    assert!(!lines.concat().contains("9:45am"), "one time for one message");
    let ((x, top), (_, end)) = (find(&lines, "ls"), find(&lines, "a message"));
    r.mouse(MouseEventKind::Down(MouseButton::Left), x, top);
    r.mouse(MouseEventKind::Drag(MouseButton::Left), 38, end + 2);
    r.mouse(MouseEventKind::Up(MouseButton::Left), 38, end + 2);
    let copied = r.copied.borrow().last().unwrap().clone();
    assert!(copied.contains("a message that goes on") && !copied.contains("am"), "{copied:?}");
    call(&mut r, "c", "last", "completed");
    call(&mut r, "d", "last", "completed");
    call(&mut r, "e", "last", "completed");
    let lines = r.draw();
    assert!(lines[usize::from(find(&lines, "3 steps").1)].trim_end().ends_with("9:45am"), "{lines:?}");
}

#[test]
fn nothing_replayed_gets_a_time_not_even_from_a_subagent() {
    let mut r = Rig::new(60, 30);
    let update = |v: serde_json::Value| FromAgent::Update(Box::new(serde_json::from_value(v).unwrap()));
    let old = json!({"sessionUpdate": "tool_call", "toolCallId": "old", "title": "old", "status": "completed"});
    r.app.state = State::Starting;
    r.say("said before");
    r.app.agent_event(update(old.clone()));
    r.app.agent_event(update(json!({"sessionUpdate": "subagent_update", "sessionId": "kid", "title": "kid"})));
    r.app.agent_event(FromAgent::In("kid".into(), Box::new(update(old))));
    r.app.agent_event(FromAgent::In("kid".into(), Box::new(chunk("kid said before"))));
    assert!(!r.draw().concat().contains("9:05am"));
    let kid = draw(&mut r.app.children[0]);
    assert!(kid.contains("kid said before") && !kid.contains("9:05am"), "{kid}");
    r.app.state = State::Working;
    r.app.agent_event(FromAgent::In("kid".into(), Box::new(chunk(" and "))));
    assert!(!draw(&mut r.app.children[0]).contains("9:05am"), "more of an old message");
    let new = json!({"sessionUpdate": "tool_call", "toolCallId": "new", "title": "new", "status": "pending"});
    r.app.agent_event(FromAgent::In("kid".into(), Box::new(update(new))));
    assert!(draw(&mut r.app.children[0]).contains("9:05am"));
}

#[tokio::test]
async fn holding_left_never_switches_between_the_grid_and_an_agent() {
    let (a, b) = (Rig::new(80, 24), Rig::new(80, 24));
    let (mut agents, _events, _senders) = together(a.app, b.app);
    let left = |agents: &mut Agents| agents.input(Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)));
    let pause = || std::thread::sleep(Duration::from_millis(550));
    agents.input(Event::Paste("ab".into()));
    for _ in 0..20 {
        left(&mut agents);
        assert!(agents.grid.is_none(), "it stops at the start");
    }
    pause();
    for _ in 0..20 {
        left(&mut agents);
        assert!(agents.grid.is_some(), "it opens the grid, and stays there");
    }
    pause();
    let mut repeat = KeyEvent::new(KeyCode::Left, KeyModifiers::NONE);
    repeat.kind = KeyEventKind::Repeat;
    agents.input(Event::Key(repeat));
    assert!(agents.grid.is_some(), "held, whatever the time between");
    pause();
    for _ in 0..20 {
        left(&mut agents);
        assert!(agents.grid.is_none(), "it goes back, and stays there");
    }
    assert_eq!(agents.shown().composer.text, "ab");
    // Another key in between, or esc, needs no pause.
    press(&mut agents, KeyCode::Home);
    left(&mut agents);
    assert!(agents.grid.is_some());
    press(&mut agents, KeyCode::Esc);
    assert!(agents.grid.is_none());
}

#[tokio::test]
async fn a_new_press_of_left_needs_no_pause_once_the_terminal_tells_of_releases() {
    use KeyEventKind::{Press, Release, Repeat};
    let (a, b) = (Rig::new(80, 24), Rig::new(80, 24));
    let (mut agents, _events, _senders) = together(a.app, b.app);
    let left = |agents: &mut Agents, kind| {
        agents.input(Event::Key(KeyEvent::new_with_kind(KeyCode::Left, KeyModifiers::NONE, kind)));
    };
    let hold = |agents: &mut Agents| {
        left(agents, Press);
        (0..20).for_each(|_| left(agents, Repeat));
        let open = agents.grid.is_some();
        left(agents, Release);
        assert_eq!(agents.grid.is_some(), open, "letting go does nothing");
        open
    };
    agents.input(Event::Paste("ab".into()));
    // To the start, into the grid, and back, without a pause.
    assert_eq!([(); 4].map(|_| hold(&mut agents)), [false, true, false, true]);
    assert_eq!(agents.list[0].app.composer.text, "ab");
}

#[test]
fn a_queued_message_is_timed_when_sent_and_a_refused_one_loses_its_time() {
    let mut r = Rig::new(80, 30);
    r.working();
    r.kind("later");
    r.press(KeyCode::Enter);
    r.app.clock = || Some(("2026-03-01".into(), "9:30am".into()));
    assert!(!r.draw().join("\n").contains("9:30am"));
    r.app.agent_event(FromAgent::Turn(Ok(StopReason::EndTurn)));
    assert!(r.draw().join("\n").contains("9:30am"));

    r.app.agent_event(FromAgent::Steers(true));
    r.app.clock = || Some(("2026-03-01".into(), "9:45am".into()));
    r.kind("steered");
    r.press(KeyCode::Enter);
    assert!(r.draw().join("\n").contains("9:45am"));
    r.app.agent_event(FromAgent::Steered(Steered::Not(None)));
    assert!(!r.draw().join("\n").contains("9:45am"));
}

#[test]
fn a_time_fits_the_narrowest_window() {
    for width in 1..12 {
        let mut r = Rig::new(width, 12);
        r.app.clock = || Some(("2026-03-02".into(), "12:00pm".into()));
        r.working();
        r.say("hello there");
        r.app.agent_event(FromAgent::Update(Box::new(
            serde_json::from_value(json!({"sessionUpdate": "tool_call", "toolCallId": "a", "title": "ls"})).unwrap(),
        )));
        r.draw();
    }
}

impl Rig {
    fn working_on(&mut self, text: &str) {
        self.kind(text);
        self.press(KeyCode::Enter);
        assert!(matches!(self.sent.try_recv(), Ok(ToAgent::Prompt(_))));
    }
}

// ---- Subagents of agy, which only its files tell of ----

/// A home folder with agy's files in it.
struct AgyHome(tempfile::TempDir);

impl AgyHome {
    fn new() -> Self {
        let home = Self(tempfile::tempdir().unwrap());
        std::fs::create_dir_all(home.0.path().join(".gemini/antigravity-cli")).unwrap();
        home.db()
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE conversation_summaries (conversation_id text PRIMARY KEY, agent_name text NOT NULL,
                     parent_conversation_id text NOT NULL, status text NOT NULL, last_modified_time datetime NOT NULL,
                     not_fully_idle numeric NOT NULL DEFAULT false, killed numeric NOT NULL DEFAULT false)",
            )
            .unwrap();
        home
    }
    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.0.path().join(".gemini/antigravity-cli/conversation_summaries.db")).unwrap()
    }
    fn is(&self, id: &str, parent: &str, status: &str, changed: &str) {
        let status = format!("CASCADE_RUN_STATUS_{status}");
        let row = [id, "research", parent, &status, changed];
        self.db()
            .execute("INSERT OR REPLACE INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, 0, 0)", row)
            .unwrap();
    }
    fn write(&self, id: &str, text: &str) {
        use std::io::Write;
        let folder = self.0.path().join(".gemini/antigravity-cli/brain").join(id).join(".system_generated/logs");
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("transcript_full.jsonl");
        let mut file = std::fs::File::options().create(true).append(true).open(path).unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }
    fn line(&self, id: &str, line: Value) {
        self.write(id, &format!("{line}\n"));
    }
    /// The agent starts a subagent, as its own transcript has it.
    fn launch(&self, step: u64, id: &str, role: &str) {
        let args = json!({"Role": role, "TypeName": "research", "Prompt": "look"});
        let calls = json!([{"name": "read_file", "args": {}}, {"name": "invoke_subagent", "args": args}]);
        self.line("s1", json!({"step_index": step, "type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": calls}));
        let made = json!({"conversationId": id});
        let text =
            format!("Created At: x\nCompleted At: y\nCreated the following subagent:\n{made}\nThe subagent will");
        self.line("s1", json!({"step_index": step + 2, "type": "GENERIC", "status": "DONE", "content": text}));
    }
    fn follow(&self) -> (Live, UnboundedSender<FromAgent>) {
        let (tx, events) = unbounded_channel();
        let agent = tokio::spawn(crate::agy::follow(self.0.path().into(), "s1".into(), tx.clone()));
        (Live { rig: Rig::new(100, 40), events, agent }, tx)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn subagents_of_agy_show_from_its_own_files() {
    let home = AgyHome::new();
    home.is("old", "s1", "IDLE", "1");
    home.is("stuck", "s1", "RUNNING", "1");
    home.is("other", "s2", "RUNNING", "1");
    home.launch(1, "old", "Old one");
    let (mut l, _events) = home.follow();
    tokio::time::sleep(Duration::from_millis(300)).await;

    home.launch(7, "kid", "Evil\u{1b}]0;OWNED\u{7} auditor");
    home.is("../../kid", "s1", "RUNNING", "2");
    home.is("kid", "s1", "RUNNING", "2");
    let told = "The following is\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=t sender=s1 priority=HIGH content=audit the\ntests\n</SYSTEM_MESSAGE>";
    home.line("kid", json!({"step_index": 0, "type": "SYSTEM_MESSAGE", "status": "DONE", "content": told}));
    let calls = json!([{"name": "run_command", "args": {"CommandLine": "just test"}}]);
    home.line("kid", json!({"step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": calls}));
    let screen = l.see("Evil auditor ● working").await;
    for bad in ["Old one", "2 subagents", "OWNED", "just test"] {
        assert!(!screen.contains(bad), "{bad}: {screen}");
    }

    let result = json!({"step_index": 2, "type": "GENERIC", "status": "DONE", "content": "Created At: x\nall pass"});
    home.line("kid", result);
    let args = json!({"Recipient": "s1", "Message": "the tests are fine\u{1b}[2J"});
    let calls = json!([{"name": "send_message", "args": args}]);
    let report =
        json!({"step_index": 3, "type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": calls}).to_string();
    // A line that is still being written waits for its end.
    let (start, end) = report.split_at(40);
    home.write("kid", start);
    tokio::time::sleep(Duration::from_millis(200)).await;
    home.write("kid", &format!("{end}\n"));
    home.line("kid", json!({"step_index": 5, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "I sent it."}));
    home.is("kid", "s1", "IDLE", "3");
    let screen = l.see("Evil auditor ✓ done").await;
    assert!(screen.contains("◂ Result from Evil auditor") && screen.contains("the tests are fine"), "{screen}");
    assert!(!screen.contains("I sent it."), "its report is its result:\n{screen}");
    let child = draw(&mut l.rig.app.children[0]);
    for part in ["Told to do", "audit the", "just test", "Reported back", "I sent it."] {
        assert!(child.contains(part), "{part}: {child}");
    }

    // One it starts itself belongs to it, and an old one counts once it works again.
    home.is("deep", "kid", "RUNNING", "4");
    home.is("old", "s1", "RUNNING", "4");
    l.see("2 subagents working").await;
    assert_eq!((l.rig.app.children.len(), l.rig.app.running()), (3, 2));
    assert!(draw(&mut l.rig.app.children[0]).contains("▸ 1 subagent · research ● working"));
    l.agent.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_problem_with_agys_files_is_told_once() {
    let home = AgyHome::new();
    home.db().execute_batch("DROP TABLE conversation_summaries").unwrap();
    let (mut l, _events) = home.follow();
    l.see("Some subagents may not show").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(l.events.try_recv().is_err());
    l.agent.abort();
}
