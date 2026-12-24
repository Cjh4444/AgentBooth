//! The panel above the prompt: approvals, questions from the agent, and settings.

use std::time::{Duration, Instant};

use agent_client_protocol::v1::schema::{
    ElicitationContentValue as Value, PermissionOptionKind, RequestPermissionRequest, ToolCallUpdateFields, ToolKind,
};
use ratatui::style::{Color, Style};
use serde_json::Value as Json;
use unicode_width::UnicodeWidthStr;

use crate::{
    agent::{Answers, Reply},
    text::{Row, clean, copy_box, one_line, plain},
    transcript::{Tool, blank, diff_rows, places_text, shows_all, tool_body},
};

/// Keys typed as an approval appears were meant for the prompt, so they don't count.
pub const SETTLE: Duration = Duration::from_millis(500);
/// Columns the border needs beside the title, for "Allow?" and "(+10 waiting)".
const BORDER: usize = 24;
const NO_DETAILS: &str = "⚠ The agent gave no details of what this will do, only the name above.";
const CUT: &str = "⚠ Not all of it is shown: booth kept only part of what this call said before.";

pub struct Panel {
    pub title: String,
    pub options: Vec<(String, String)>,
    pub selected: Option<usize>,
    pub checked: Vec<bool>,
    pub multi: bool,
    pub scroll: usize,
    pub hint: String,
    body: Body,
    kind: Kind,
    ready: Instant,
    /// A plan waiting for approval.
    pub plan: Option<String>,
}

enum Body {
    None,
    Text(String),
    Tool { titles: Vec<String>, parts: Vec<Part> },
}

/// Something known about what an approval allows. All of it is cleaned.
#[derive(PartialEq)]
enum Part {
    /// A label and what goes in the box.
    Boxed(&'static str, String),
    Diff((String, String, String)),
    Text(String),
    Warning(&'static str),
}

enum Kind {
    Permission {
        reply: Reply<String>,
        reject: Option<String>,
        /// The tool call it is about, and what the request itself says of it.
        call: String,
        asked: Box<ToolCallUpdateFields>,
    },
    Question(Question),
    Setting(String),
    /// The models of every agent.
    Model,
}

struct Question {
    message: String,
    fields: Vec<Field>,
    at: usize,
    answers: Answers,
    reply: Reply<Answers>,
}

struct Field {
    key: String,
    custom: Option<String>,
    title: String,
    options: Vec<(String, String)>,
    multi: bool,
    kind: String,
    required: bool,
}

pub enum Outcome {
    Open(Box<Panel>),
    Closed,
    /// The user refused a plan, which ends the agent's turn.
    PlanRefused,
    Set {
        id: String,
        value: String,
    },
    Model(String),
}

impl Panel {
    fn new(title: String, body: Body, options: Vec<(String, String)>, kind: Kind) -> Self {
        Self {
            title,
            checked: vec![false; options.len()],
            options,
            selected: None,
            multi: false,
            scroll: 0,
            hint: String::new(),
            body,
            kind,
            ready: Instant::now(),
            plan: None,
        }
    }

    /// `known` is what the conversation has of the tool call, as the request may leave that out.
    pub fn permission(r: RequestPermissionRequest, known: Option<&Tool>, reply: Reply<String>) -> Self {
        let (call, asked) = (r.tool_call.tool_call_id.to_string(), Box::new(r.tool_call.fields));
        let mut plan = None;
        if let Some(raw) = asked.raw_input.as_ref().filter(|_| asked.kind == Some(ToolKind::SwitchMode)) {
            plan = raw["plan"].as_str().map(clean);
        }
        let reject = r.options.iter().find(|o| o.kind == PermissionOptionKind::RejectOnce);
        let reject = reject.map(|o| o.option_id.to_string());
        let options = r.options.iter().map(|o| (one_line(&o.name), o.option_id.to_string())).collect();
        let title = title(&asked, known);
        let (titles, parts) = describe(&asked, known);
        let body = Body::Tool { titles, parts };
        let mut panel = Self::new(title, body, options, Kind::Permission { reply, reject, call, asked });
        panel.ready += SETTLE;
        let review = if plan.is_some() { "r to comment on it · " } else { "" };
        panel.hint = format!("{review}number or click to answer · esc to refuse");
        panel.plan = plan;
        panel
    }

    pub fn setting(title: String, id: String, options: Vec<(String, String)>, current: &str) -> Self {
        let selected = options.iter().position(|(_, v)| v == current);
        let mut panel = Self::new(title, Body::None, options, Kind::Setting(id));
        panel.selected = selected;
        panel.hint = "↑↓ enter · esc to close".into();
        panel
    }

    pub fn models(options: Vec<(String, String)>, current: &str) -> Self {
        Self { kind: Kind::Model, ..Self::setting("Model".into(), String::new(), options, current) }
    }

    /// `None` when there is nothing booth knows how to ask; the request is then cancelled.
    pub fn question(message: String, schema: &Json, reply: Reply<Answers>) -> Option<Self> {
        let fields = fields(schema);
        if fields.is_empty() {
            reply(None);
            return None;
        }
        let q = Question { message, fields, at: 0, answers: Answers::new(), reply };
        Some(Self::ask(q))
    }

    fn ask(q: Question) -> Self {
        let field = &q.fields[q.at];
        let step = if q.fields.len() > 1 { format!(" ({} of {})", q.at + 1, q.fields.len()) } else { String::new() };
        let body =
            if field.title == q.message { field.title.clone() } else { format!("{}\n\n{}", q.message, field.title) };
        let (options, multi) = (field.options.clone(), field.multi);
        let mut hint = match (options.is_empty(), multi) {
            (true, _) => "type an answer and press enter".to_owned(),
            (_, true) => "numbers toggle · enter to confirm".into(),
            _ => "number or click to answer".into(),
        };
        if !options.is_empty() && field.custom.is_some() {
            hint.push_str(" · or type your own");
        }
        let mut panel = Self::new(format!("Question{step}"), Body::Text(body), options, Kind::Question(q));
        panel.multi = multi;
        panel.hint = hint + " · esc to dismiss";
        panel.ready += SETTLE;
        panel
    }

    /// Name who wants this, on the border and, where that is too narrow, above what is asked.
    pub fn asked_by(&mut self, who: &str) {
        self.title = format!("{who} wants to {}", self.title);
        if let Body::Tool { titles, .. } = &mut self.body {
            titles.insert(0, self.title.clone());
        }
    }

    /// Something new is known of a tool call. If this asks about it, the user has yet to read that.
    pub fn learn(&mut self, id: &str, known: &Tool) {
        let Kind::Permission { call, asked, .. } = &self.kind else { return };
        let Body::Tool { titles, parts } = &mut self.body else { return };
        if call != id {
            return;
        }
        let (mut new_titles, new_parts) = describe(asked, Some(known));
        // Who asks, or what this was called when it came.
        if titles.first() == Some(&self.title) && new_titles.first() != Some(&self.title) {
            new_titles.insert(0, self.title.clone());
        }
        if (&*titles, &*parts) != (&new_titles, &new_parts) {
            (*titles, *parts) = (new_titles, new_parts);
            self.unsettle();
        }
    }

    pub fn is_permission(&self) -> bool {
        matches!(self.kind, Kind::Permission { .. })
    }

    pub fn is_setting(&self) -> bool {
        matches!(self.kind, Kind::Setting(_) | Kind::Model)
    }

    /// Whether the prompt editor stays usable for a typed answer.
    pub fn takes_text(&self) -> bool {
        matches!(self.kind, Kind::Question(_))
    }

    /// Ignore keys for a moment: the user is only now seeing this.
    pub fn unsettle(&mut self) {
        self.ready = Instant::now() + SETTLE;
    }

    /// False while keys may still be meant for the prompt. Each such key restarts the wait.
    pub fn settled(&mut self) -> bool {
        if Instant::now() >= self.ready {
            return true;
        }
        self.unsettle();
        false
    }

    pub fn body(&self, width: usize) -> Vec<Row> {
        match &self.body {
            Body::None => Vec::new(),
            Body::Text(t) => plain(t, Style::new(), width),
            Body::Tool { titles, parts } => {
                // The border has room for one short title. Whatever is being allowed must show in full.
                let hidden = titles.iter().filter(|t| **t != self.title || t.width() + BORDER > width);
                let mut rows: Vec<Row> = hidden.flat_map(|t| plain(t, Style::new(), width)).collect();
                rows.extend(parts.iter().flat_map(|part| match part {
                    Part::Boxed(label, text) => copy_box(label, text, width),
                    Part::Diff(diff) => diff_rows(diff, width),
                    // Not as markdown, which would leave out the * of a command and more.
                    Part::Text(text) => plain(text, Style::new(), width),
                    Part::Warning(text) => plain(text, Style::new().fg(Color::Yellow), width),
                }));
                rows
            }
        }
    }

    pub fn step(&mut self, down: bool) {
        let n = self.options.len();
        if n > 0 {
            self.selected = Some(match (self.selected, down) {
                (None, true) => 0,
                (None, false) => n - 1,
                (Some(i), true) => (i + 1) % n,
                (Some(i), false) => (i + n - 1) % n,
            });
        }
    }

    /// Pick an option by number, or toggle it when several are allowed.
    pub fn choose(mut self: Box<Self>, index: usize) -> Outcome {
        if index >= self.options.len() {
            return Outcome::Open(self);
        }
        if self.multi {
            self.checked[index] = !self.checked[index];
            self.selected = Some(index);
            return Outcome::Open(self);
        }
        let value = self.options.swap_remove(index).1;
        match self.kind {
            Kind::Permission { reply, reject, .. } => {
                let refused = self.plan.is_some() && reject.as_ref() == Some(&value);
                reply(Some(value));
                if refused { Outcome::PlanRefused } else { Outcome::Closed }
            }
            Kind::Setting(id) => Outcome::Set { id, value },
            Kind::Model => Outcome::Model(value),
            Kind::Question(mut q) => {
                q.answers.insert(q.fields[q.at].key.clone(), typed(&q.fields[q.at].kind, value));
                next(q)
            }
        }
    }

    /// Enter: confirm the highlighted option, the checked options or typed text.
    pub fn confirm(mut self: Box<Self>, text: &str) -> Outcome {
        let text = text.trim();
        if !matches!(self.kind, Kind::Question(_)) || (!self.multi && text.is_empty() && self.selected.is_some()) {
            return match self.selected {
                Some(i) => self.choose(i),
                None => Outcome::Open(self),
            };
        }
        let Kind::Question(q) = &mut self.kind else { return Outcome::Open(self) };
        let field = &q.fields[q.at];
        let picked: Vec<String> =
            self.options.iter().zip(&self.checked).filter(|(_, on)| **on).map(|((_, v), _)| v.clone()).collect();
        if field.required && picked.is_empty() && text.is_empty() {
            return Outcome::Open(self);
        }
        if !picked.is_empty() {
            q.answers.insert(field.key.clone(), Value::StringArray(picked));
        }
        if !text.is_empty() {
            let key = field.custom.as_ref().unwrap_or(&field.key);
            q.answers.insert(key.clone(), typed(&field.kind, text.to_owned()));
        }
        match self.kind {
            Kind::Question(q) => next(q),
            _ => Outcome::Closed,
        }
    }

    /// Esc: refuse, dismiss or close.
    pub fn refuse(self) {
        match self.kind {
            Kind::Permission { reply, reject, .. } => reply(reject),
            Kind::Question(q) => (q.reply)(None),
            Kind::Setting(_) | Kind::Model => {}
        }
    }

    /// The turn was cancelled or booth is closing.
    pub fn cancel(self) {
        match self.kind {
            Kind::Permission { reply, .. } => reply(None),
            _ => self.refuse(),
        }
    }
}

fn title(asked: &ToolCallUpdateFields, known: Option<&Tool>) -> String {
    one_line(asked.title.as_deref().or(known.map(|k| k.title.as_str())).unwrap_or("Use a tool"))
}

/// Everything booth knows about what an approval allows: what the request says, and what the
/// call said before if that is something else. One never takes the place of the other.
fn describe(asked: &ToolCallUpdateFields, known: Option<&Tool>) -> (Vec<String>, Vec<Part>) {
    let (text, mut diffs) = tool_body(asked.content.as_deref().unwrap_or_default());
    let mut texts = vec![text];
    let mut inputs: Vec<String> = asked.raw_input.iter().filter(|i| !blank(i)).map(|i: &Json| i.to_string()).collect();
    let mut places = asked.locations.as_deref().map(places_text).unwrap_or_default();
    let mut titles = vec![title(asked, known)];
    let mut missing = false;
    if let Some(k) = known {
        diffs.extend(k.diffs.iter().filter(|d| !diffs.contains(d)).cloned().collect::<Vec<_>>());
        texts.extend((texts[0] != k.text).then(|| k.text.clone()));
        titles.extend((titles[0] != k.title).then(|| k.title.clone()));
        // What was cut counts as said again if the request goes on from there.
        let again = |i: &String| *i == k.input.text || (k.input.cut && i.starts_with(&k.input.text));
        if k.input.text.is_empty() || !inputs.first().is_some_and(again) {
            missing |= k.input.cut;
            inputs.extend(Some(k.input.text.clone()).filter(|i| !i.is_empty()));
        }
        missing |= k.places.cut;
        places = format!("{places}\n{}", k.places.text);
    }

    let mut parts = Vec::new();
    for (input, said) in inputs.iter().zip([["command", "input"], ["command said before", "input said before"]]) {
        match serde_json::from_str(input) {
            Ok(Json::Object(mut fields)) => {
                if let Some(command) = fields.get("command").filter(|c| !blank(c)) {
                    parts.push(Part::Boxed(said[0], value_text(command)));
                    fields.remove("command");
                }
                // These add nothing where the same shows in full already.
                fields.retain(|key, value| {
                    let value = value.as_str().map(visible);
                    !value.is_some_and(|v| match key.as_str() {
                        "description" | "plan" => texts.contains(&v),
                        "file_path" | "path" => diffs.iter().any(|d| d.0 == v),
                        "old_string" => diffs.iter().any(|d| d.1 == v && shows_all(d)),
                        "new_string" | "content" => diffs.iter().any(|d| d.2 == v && shows_all(d)),
                        _ => false,
                    })
                });
                if !fields.is_empty() {
                    let all = serde_json::to_string_pretty(&fields).unwrap_or_else(|_| input.clone());
                    parts.push(Part::Boxed(said[1], visible(&all)));
                }
            }
            Ok(other) => parts.push(Part::Boxed(said[1], value_text(&other))),
            // It was cut.
            Err(_) => parts.push(Part::Boxed(said[1], visible(input))),
        }
    }
    let mut named: Vec<&str> = Vec::new();
    for place in places.lines().filter(|p| !p.is_empty()) {
        let quoted = Json::from(place).to_string();
        let shown = diffs.iter().any(|d| d.0 == place) || inputs.iter().any(|i| i.contains(&quoted));
        if !shown && !named.contains(&place) {
            named.push(place);
        }
    }
    let files = named.iter().map(|p| Part::Text(format!("File: {p}"))).collect::<Vec<_>>();
    parts.extend(diffs.into_iter().map(Part::Diff));
    parts.extend(texts.into_iter().filter(|t| !t.trim().is_empty()).map(Part::Text));
    parts.extend(files);
    if missing {
        // First, as the rest may need scrolling.
        parts.insert(0, Part::Warning(CUT));
    } else if parts.is_empty() {
        parts.push(Part::Warning(NO_DETAILS));
    }
    // The command box shows it already.
    let boxed =
        |t: &String| parts.iter().any(|p| matches!(p, Part::Boxed("command", c) if one_line(c) == t.trim_matches('`')));
    titles.retain(|t| !boxed(t));
    (titles, parts)
}

/// A string as it is, and anything else as JSON.
fn value_text(value: &Json) -> String {
    visible(&value.as_str().map_or_else(|| value.to_string(), str::to_owned))
}

/// Cleaned, but with what cleaning takes out written as `\u{1b}`: a program would still get it.
fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, ' '..='~' | '\n' | '\t') || !clean(c.encode_utf8(&mut [0; 4])).is_empty() {
            out.push(c);
        } else {
            out.extend(c.escape_unicode());
        }
    }
    clean(&out)
}

fn next(mut q: Question) -> Outcome {
    q.at += 1;
    if q.at < q.fields.len() {
        return Outcome::Open(Box::new(Panel::ask(q)));
    }
    (q.reply)(Some(q.answers));
    Outcome::Closed
}

fn typed(kind: &str, text: String) -> Value {
    match kind {
        "boolean" => Value::Boolean(text == "true"),
        "integer" => text.parse().map_or(Value::String(text), Value::Integer),
        "number" => text.parse().map_or(Value::String(text), Value::Number),
        _ => Value::String(text),
    }
}

/// Read a form. A `<key>_custom` field is the "other" answer for `<key>`.
fn fields(schema: &Json) -> Vec<Field> {
    let Some(properties) = schema["properties"].as_object() else { return Vec::new() };
    let required = |key: &str| schema["required"].as_array().is_some_and(|r| r.iter().any(|k| k == key));
    let is_custom = |key: &str| key.strip_suffix("_custom").is_some_and(|base| properties.contains_key(base));
    properties
        .iter()
        .filter(|(key, _)| !is_custom(key))
        .map(|(key, p)| {
            let multi = p["type"] == "array";
            let source = if multi { &p["items"] } else { p };
            let mut options: Vec<(String, String)> = Vec::new();
            for o in ["oneOf", "anyOf"].iter().filter_map(|k| source[*k].as_array()).flatten() {
                if let Some(value) = o["const"].as_str() {
                    let title = o["title"].as_str().unwrap_or(value);
                    let detail = o["description"].as_str().map(|d| format!(" - {d}")).unwrap_or_default();
                    options.push((one_line(&format!("{title}{detail}")), value.to_owned()));
                }
            }
            for value in source["enum"].as_array().into_iter().flatten().filter_map(Json::as_str) {
                options.push((one_line(value), value.to_owned()));
            }
            if p["type"] == "boolean" {
                options = vec![("Yes".into(), "true".into()), ("No".into(), "false".into())];
            }
            let text = |k: &str| p[k].as_str().map(clean);
            let custom = format!("{key}_custom");
            Field {
                title: match (text("title"), text("description")) {
                    (Some(t), Some(d)) if t != d => format!("{t}: {d}"),
                    (t, d) => t.or(d).unwrap_or_else(|| clean(key)),
                },
                custom: properties.contains_key(&custom).then_some(custom),
                options,
                multi,
                kind: p["type"].as_str().unwrap_or("string").to_owned(),
                required: required(key),
                key: key.clone(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn answers_single_multiple_and_typed_questions() {
        let schema = serde_json::json!({"type": "object", "properties": {
            "q0": {"type": "string", "title": "One", "oneOf": [{"const": "a", "title": "A"}, {"const": "b", "title": "B"}]},
            "q0_custom": {"type": "string"},
            "q1": {"type": "array", "title": "Many", "items": {"anyOf": [{"const": "x", "title": "X"}, {"const": "y", "title": "Y"}]}},
            "q2": {"type": "string", "title": "Pick or type", "oneOf": [{"const": "c", "title": "C"}]},
            "q2_custom": {"type": "string"},
        }});
        let (tx, rx) = mpsc::channel();
        let panel = Panel::question("Hi".into(), &schema, Box::new(move |a| tx.send(a).unwrap())).unwrap();
        let open = |o| if let Outcome::Open(p) = o { p } else { panic!("closed early") };
        let p = open(Box::new(panel).choose(1));
        let p = open(open(p.choose(0)).choose(1));
        let p = open(p.confirm(""));
        assert!(matches!(p.confirm("mine"), Outcome::Closed));
        let answers = serde_json::to_value(rx.recv().unwrap().unwrap()).unwrap();
        assert_eq!(answers, serde_json::json!({"q0": "b", "q1": ["x", "y"], "q2_custom": "mine"}));
    }
}
