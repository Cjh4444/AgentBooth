//! Messages the user sends while the agent works, for agents that take them.
//! They wait in the queue like any other, and leave it early if the agent can have them now.

use super::{App, State};
use crate::{
    agent::{Steered, ToAgent},
    panel::Panel,
    transcript::Item,
};

#[derive(Default)]
pub(super) struct Steering {
    /// Whether the agent takes messages while it works.
    pub ok: bool,
    /// The one the agent hasn't confirmed yet. Later ones wait for it, so they can't overtake it.
    pub sent: Option<Sent>,
    /// This turn takes no more: it's ending, or it didn't take one.
    pub closed: bool,
    /// Whether the agent may have missed a message, and the user hasn't sent another since hearing so.
    pub unsure: bool,
}

pub(super) struct Sent {
    text: String,
    /// Where it is in the transcript.
    at: usize,
    /// The user stopped the turn since, so it must not start another.
    stopped: bool,
}

impl Steering {
    pub fn text(&self) -> Option<&String> {
        self.sent.as_ref().map(|s| &s.text)
    }
}

impl App {
    /// Whether the agent can have this now. Not while it asks something, which a message could answer or cancel.
    fn steerable(&self, text: &str) -> bool {
        let s = &self.steering;
        let open = s.ok && !s.closed && s.sent.is_none() && self.state == State::Working;
        open && self.handoff.is_none()
            && self.panels.iter().all(|p| Panel::is_setting(p))
            && !text.trim_start().starts_with('/')
    }

    /// Send the first queued prompt into the running turn, if the agent can have it now.
    pub(super) fn steer(&mut self) {
        if !self.queue.front().is_some_and(|text| self.steerable(text)) {
            return;
        }
        let Some(text) = self.queue.pop_front() else { return };
        self.send(ToAgent::Steer(self.attach.blocks(&self.cwd, &text)));
        let at = self.transcript.len();
        self.show_prompt(text.clone());
        self.steering.sent = Some(Sent { text, at, stopped: false });
    }

    pub(super) fn steered(&mut self, answer: Steered) {
        // One that was given up on when the agent stopped may still be answered.
        let Some(Sent { text, at, stopped }) = self.steering.sent.take() else { return };
        match answer {
            Steered::Taken => {
                if let Some(bus) = &self.bus {
                    _ = bus.user_spoke();
                }
                self.own_turn = true;
            }
            Steered::Unsure(why) => {
                self.close_steering();
                self.steering.unsure = true;
                // Comments on a review were never typed in the prompt.
                self.composer.remember(&text);
                let start: String = text.chars().take(60).collect();
                self.transcript.push(Item::Error(format!(
                    "The agent may or may not have your message \"{}\": {why}. It won't be sent again by itself. \
                     To send it again, press ↑ in the prompt to get it back.",
                    crate::text::one_line(&start)
                )));
            }
            Steered::Not(why) => {
                let why = why.map(|w| format!(": {w}")).unwrap_or_default();
                let next = if stopped || self.state == State::Gone {
                    self.give_back(&text);
                    "so it's back in the prompt"
                } else {
                    self.close_steering();
                    self.queue.push_front(text);
                    "so it goes as the next prompt"
                };
                let note = format!("The agent didn't take the message sent here, {next}{why}");
                self.transcript.replace(at, Item::Notice(note));
            }
        }
        // Whatever waited for the answer, if the turn ended first.
        if self.state == State::Idle {
            self.send_next();
        }
    }

    pub(super) fn close_steering(&mut self) {
        self.steering.closed = self.state == State::Working;
    }

    pub(super) fn stop_steering(&mut self) {
        self.close_steering();
        if let Some(sent) = &mut self.steering.sent {
            sent.stopped = true;
        }
    }

    /// Whether ↑ takes back a queued message: only into an empty prompt, never into an answer or a search.
    pub(super) fn can_take_back(&self) -> bool {
        !self.queue.is_empty() && self.composer.text.is_empty() && self.takes_image()
    }

    /// Move the newest queued message into the prompt.
    pub(super) fn take_back(&mut self) {
        let Some(text) = self.queue.pop_back() else { return };
        // Forgets a place in the history, so ↓ doesn't replace the message.
        self.composer.take();
        self.composer.set(text);
        self.completion = 0;
        // An earlier prompt that ↑ brings back looks the same, but was sent.
        self.say("Taken out of the queue");
    }

    /// Put a message ahead of what the user is writing, wherever that is set aside.
    fn give_back(&mut self, text: &str) {
        let join = |now: &str| if now.is_empty() { text.to_owned() } else { format!("{text}\n{now}") };
        match self.draft.as_mut().or(self.searching.as_mut()) {
            Some(draft) => *draft = join(draft),
            None => self.composer.set(join(&self.composer.text)),
        }
    }

    /// What enter does with a prompt while the agent is busy.
    pub(super) fn send_hint(&self) -> Option<&'static str> {
        let busy = matches!(self.state, State::Starting | State::Working) || self.steering.sent.is_some();
        if !busy
            || self.child.is_some()
            || !self.panels.is_empty()
            || self.searching.is_some()
            || self.composer.text.starts_with(':')
        {
            return None;
        }
        Some(if self.queue.is_empty() && self.steerable(&self.composer.text) {
            " enter sends it · read after the current step "
        } else {
            " enter queues it until the agent is free "
        })
    }
}
