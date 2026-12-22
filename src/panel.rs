//! The panel above the prompt: approvals, questions from the agent, and settings.

use std::time::{Duration, Instant};

use agent_client_protocol::v1::schema::{
    ElicitationContentValue as Value, PermissionOptionKind, RequestPermissionRequest, ToolKind,
};
use ratatui::style::Style;
use serde_json::Value as Json;
use unicode_width::UnicodeWidthStr;

use crate::{
    agent::{Answers, Reply},
    text::{Row, clean, copy_box, markdown, one_line, plain},
    transcript::{diff_rows, tool_body},
};

/// Keys typed as an approval appears were meant for the prompt, so they don't count.
pub const SETTLE: Duration = Duration::from_millis(500);
/// Columns the border needs beside the title, for "Allow?" and "(+10 waiting)".
const BORDER: usize = 24;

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
    Tool { titles: Vec<String>, command: Option<String>, text: String, diffs: Vec<(String, String, String)> },
}

enum Kind {
    Permission { reply: Reply<String>, reject: Option<String> },
    Question(Question),
    Setting(String),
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

    /// `known` is what the conversation calls the tool call, where it may be cut or folded away.
    pub fn permission(r: RequestPermissionRequest, known: Option<&str>, reply: Reply<String>) -> Self {
        let fields = r.tool_call.fields;
        let (text, diffs) = tool_body(&fields.content.unwrap_or_default());
        let (mut command, mut extra, mut plan) = (None, None, None);
        if let Some(Json::Object(mut raw)) = fields.raw_input {
            if fields.kind == Some(ToolKind::SwitchMode) {
                plan = raw.get("plan").and_then(Json::as_str).map(clean);
            }
            if let Some(Json::String(c)) = raw.get("command") {
                command = Some(clean(c));
                raw.remove("command");
            }
            // Show whatever the panel would otherwise hide.
            if !raw.is_empty() && (command.is_some() || (text.is_empty() && diffs.is_empty())) {
                extra = serde_json::to_string_pretty(&raw).ok().map(|j| clean(&j));
            }
        }
        let text = [Some(text), extra.map(|j| format!("```json\n{j}\n```"))].into_iter().flatten().collect::<Vec<_>>();
        let reject = r.options.iter().find(|o| o.kind == PermissionOptionKind::RejectOnce);
        let reject = reject.map(|o| o.option_id.to_string());
        let options = r.options.iter().map(|o| (one_line(&o.name), o.option_id.to_string())).collect();
        let title = one_line(fields.title.as_deref().or(known).unwrap_or("Use a tool"));
        let mut titles = vec![title.clone()];
        titles.extend(known.filter(|k| *k != title).map(str::to_owned));
        // The command box shows it already.
        let boxed = command.as_deref().map(one_line);
        titles.retain(|t| boxed.as_deref() != Some(t.trim_matches('`')));
        let body = Body::Tool { titles, command, text: text.join("\n\n"), diffs };
        let mut panel = Self::new(title, body, options, Kind::Permission { reply, reject });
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

    pub fn is_permission(&self) -> bool {
        matches!(self.kind, Kind::Permission { .. })
    }

    pub fn is_setting(&self) -> bool {
        matches!(self.kind, Kind::Setting(_))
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
            Body::Tool { titles, command, text, diffs } => {
                // The border has room for one short title. Whatever is being allowed must show in full.
                let hidden = titles.iter().filter(|t| **t != self.title || t.width() + BORDER > width);
                let mut rows: Vec<Row> = hidden.flat_map(|t| plain(t, Style::new(), width)).collect();
                rows.extend(command.iter().flat_map(|c| copy_box("command", c, width)));
                rows.extend(diffs.iter().flat_map(|d| diff_rows(d, width)));
                rows.extend(markdown(text, width));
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
            Kind::Permission { reply, reject } => {
                let refused = self.plan.is_some() && reject.as_ref() == Some(&value);
                reply(Some(value));
                if refused { Outcome::PlanRefused } else { Outcome::Closed }
            }
            Kind::Setting(id) => Outcome::Set { id, value },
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
            Kind::Permission { reply, reject } => reply(reject),
            Kind::Question(q) => (q.reply)(None),
            Kind::Setting(_) => {}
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
