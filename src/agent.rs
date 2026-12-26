//! Runs one ACP agent and turns its traffic into events for the UI.

use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};

use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, Client, Error, UntypedMessage, is_connection_terminated,
    is_incoming_transport_closed,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo, Responder,
        schema::{
            CancelNotification, ClientCapabilities, ContentBlock, CreateElicitationRequest, CreateElicitationResponse,
            ElicitationAcceptAction, ElicitationAction, ElicitationCapabilities, ElicitationContentValue,
            ElicitationFormCapabilities, ElicitationMode, ElicitationScope, Implementation, InitializeRequest,
            LoadSessionRequest, McpServer, NewSessionRequest, PromptRequest, PromptResponse, RequestPermissionOutcome,
            RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome, SessionConfigOption,
            SessionConfigOptionCategory, SessionConfigOptionValue, SessionId, SessionNotification, SessionUpdate,
            SetSessionConfigOptionRequest, StopReason, SubagentCapabilities,
        },
    },
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::{
    agy,
    app::choices,
    attach::Found,
    config::AgentConfig,
    text::{clean, one_line},
};

/// How long the agent gets to say that it has a message sent while it works.
const STEER_WAIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 10 });
/// How long it gets to change to the model the user started it with.
const MODEL_WAIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 20 });

pub enum ToAgent {
    Prompt(Vec<ContentBlock>),
    /// The user's message for the turn that is running.
    Steer(Vec<ContentBlock>),
    /// Goes ahead of the next prompt, as a block of its own.
    Context(String),
    Cancel,
    /// Stop one subagent, by its session id.
    CancelChild(String),
    Set {
        id: String,
        value: String,
    },
}

pub type Answers = BTreeMap<String, ElicitationContentValue>;
/// Answers a request from the agent. `None` cancels it.
pub type Reply<T> = Box<dyn FnOnce(Option<T>) + Send>;

pub enum FromAgent {
    /// An event and the session the agent says it's for: its own or a subagent's.
    In(String, Box<FromAgent>),
    /// Whether the agent takes images. Comes before `Ready`.
    Images(bool),
    /// Whether the agent takes messages while it works. Comes before `Ready`.
    Steers(bool),
    /// What became of a `Steer`. Comes once for each.
    Steered(Steered),
    /// Something booth itself looked up for the prompt.
    Found(Found),
    Ready {
        session: String,
        options: Vec<SessionConfigOption>,
    },
    Update(Box<SessionUpdate>),
    Permission(Box<RequestPermissionRequest>, Reply<String>),
    Question {
        message: String,
        schema: serde_json::Value,
        reply: Reply<Answers>,
    },
    Turn(Result<StopReason, String>),
    Reported(Box<PromptResponse>),
    Options(Vec<SessionConfigOption>),
    Failed(String),
    Exited(Option<String>),
}

#[derive(Debug, PartialEq)]
pub enum Steered {
    Taken,
    /// The agent certainly didn't take it, and why if it said so.
    Not(Option<String>),
    /// It may or may not have it, and why.
    Unsure(String),
}

impl Steered {
    fn read(answer: Result<serde_json::Value, Error>) -> Self {
        // Agents choose these words, and only a line of them is shown.
        let short = |s: &str| one_line(&s.chars().take(200).collect::<String>());
        match answer {
            Ok(r) => match r["outcome"].as_str() {
                Some("injected") => Self::Taken,
                Some("promptRequired") => Self::Not(None),
                other => Self::Unsure(short(&format!("it answered {}", other.unwrap_or("nothing booth knows")))),
            },
            // These say the request itself was no good, or its session wasn't found, so nothing was done with it.
            Err(e) if matches!(i32::from(e.code), -32700 | -32602..=-32600 | -32002) => {
                Self::Not(Some(short(&explain(&e))))
            }
            Err(e) => Self::Unsure(short(&explain(&e))),
        }
    }
}

fn explain(e: &Error) -> String {
    let detail = e.data.as_ref().map(|d| d.as_str().map_or_else(|| d.to_string(), str::to_owned));
    clean(&match detail {
        Some(d) if !d.is_empty() => format!("{}: {d}", e.message),
        _ => e.message.clone(),
    })
}

/// Change a new session to the model with this id. Returns its settings then, or why it keeps its own.
async fn use_model(
    cx: &ConnectionTo<Agent>,
    session: &SessionId,
    options: &[SessionConfigOption],
    model: String,
) -> Result<Vec<SessionConfigOption>, String> {
    let shown = one_line(&model);
    let option = options.iter().find(|o| o.category == Some(SessionConfigOptionCategory::Model));
    let Some((id, choices, current)) = option.and_then(choices) else {
        return Err(format!("It sent no models, so it isn't using {shown}."));
    };
    if current == model {
        return Ok(options.to_vec());
    }
    if !choices.iter().any(|(_, id)| *id == model) {
        return Err(format!("It doesn't offer {shown} here, so it uses its default model."));
    }
    let value = SessionConfigOptionValue::ValueId { value: model.into() };
    let request = cx.send_request(SetSessionConfigOptionRequest::new(session.clone(), id, value));
    match tokio::time::timeout(MODEL_WAIT, request.block_task()).await {
        Ok(Ok(r)) => Ok(r.config_options),
        Ok(Err(e)) => Err(format!("It refused {shown}, so it uses its default model. {}", explain(&e))),
        Err(_) => Err(format!("It didn't answer when told to use {shown}, so it may use its default model.")),
    }
}

/// Runs until the UI drops `commands` or the agent exits. Only a new session gets the `model`.
pub async fn run(
    config: AgentConfig,
    cwd: PathBuf,
    resume: Option<String>,
    model: Option<String>,
    tools: Option<McpServer>,
    commands: UnboundedReceiver<ToAgent>,
    events: UnboundedSender<FromAgent>,
) {
    let result = connect(config, cwd, (resume, model), tools, commands, events.clone()).await;
    _ = events.send(FromAgent::Exited(result.err().map(|e| explain(&e))));
}

async fn connect(
    config: AgentConfig,
    cwd: PathBuf,
    (resume, model): (Option<String>, Option<String>),
    tools: Option<McpServer>,
    mut commands: UnboundedReceiver<ToAgent>,
    events: UnboundedSender<FromAgent>,
) -> Result<(), Error> {
    // Agents may look at the folder they start in, and those in one window can have different ones.
    let program = match cwd.to_str() {
        Some(folder) => AcpAgentConfig::new("/usr/bin/env").args(["-C", folder, "--"]).args(&config.command),
        None => AcpAgentConfig::new(&config.command[0]).args(&config.command[1..]),
    };
    let agent = AcpAgent::new(program);
    // Where agy keeps what it doesn't say about its subagents.
    let home = agy::is_acp(&config.command).then(|| crate::config::home().ok()).flatten();
    let (updates, permissions, questions) = (events.clone(), events.clone(), events.clone());
    Client
        .v1()
        .name("booth")
        .on_receive_notification(
            async move |n: SessionNotification, _cx| {
                let update = FromAgent::Update(Box::new(n.update));
                _ = updates.send(FromAgent::In(n.session_id.to_string(), Box::new(update)));
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |r: RequestPermissionRequest, responder: Responder<RequestPermissionResponse>, _cx| {
                let reply = Box::new(move |choice: Option<String>| {
                    let outcome = choice.map_or(RequestPermissionOutcome::Cancelled, |id| {
                        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id))
                    });
                    _ = responder.respond(RequestPermissionResponse::new(outcome));
                });
                let session = r.session_id.to_string();
                let ask = FromAgent::Permission(Box::new(r), reply);
                _ = permissions.send(FromAgent::In(session, Box::new(ask)));
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |r: CreateElicitationRequest, responder: Responder<CreateElicitationResponse>, _cx| {
                let ElicitationMode::Form(form) = &r.mode else {
                    return responder.respond(CreateElicitationResponse::new(ElicitationAction::Cancel));
                };
                let schema = serde_json::to_value(&form.requested_schema).map_err(Error::into_internal_error)?;
                let reply = Box::new(move |answers: Option<Answers>| {
                    let action = answers.map_or(ElicitationAction::Cancel, |a| {
                        ElicitationAction::Accept(ElicitationAcceptAction::new().content(a))
                    });
                    _ = responder.respond(CreateElicitationResponse::new(action));
                });
                let ask = FromAgent::Question { message: clean(&r.message), schema, reply };
                _ = questions.send(match &form.scope {
                    ElicitationScope::Session(s) => FromAgent::In(s.session_id.to_string(), Box::new(ask)),
                    _ => ask,
                });
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(agent, async move |cx: ConnectionTo<Agent>| {
            let elicitation = ElicitationCapabilities::new().form(ElicitationFormCapabilities::new());
            let can = ClientCapabilities::new().elicitation(elicitation).subagents(SubagentCapabilities::new());
            let about = cx
                .send_request(
                    InitializeRequest::new(ProtocolVersion::V1)
                        .client_capabilities(can)
                        .client_info(Implementation::new("booth", env!("CARGO_PKG_VERSION"))),
                )
                .block_task()
                .await?;
            _ = events.send(FromAgent::Images(about.agent_capabilities.prompt_capabilities.image));
            let steers = about.meta.as_ref().and_then(|m| m.get("steering")).is_some_and(|s| s["supported"] == true);
            _ = events.send(FromAgent::Steers(steers));
            let tools: Vec<McpServer> = tools.into_iter().collect();
            let (session, options) = match resume {
                Some(id) => {
                    let id = SessionId::from(Arc::<str>::from(id));
                    let r = cx
                        .send_request(LoadSessionRequest::new(id.clone(), cwd).mcp_servers(tools))
                        .block_task()
                        .await?;
                    (id, r.config_options)
                }
                None => {
                    let r = cx.send_request(NewSessionRequest::new(cwd).mcp_servers(tools)).block_task().await?;
                    let mut options = r.config_options;
                    if let Some(model) = model {
                        // Waited for, so that the first prompt can't go to another model.
                        match use_model(&cx, &r.session_id, options.as_deref().unwrap_or_default(), model).await {
                            Ok(new) => options = Some(new),
                            Err(why) => _ = events.send(FromAgent::Failed(why)),
                        }
                    }
                    (r.session_id, options)
                }
            };
            _ = events.send(FromAgent::Ready { session: session.to_string(), options: options.unwrap_or_default() });
            // Ends with the connection.
            let mut watching = tokio::task::JoinSet::new();
            if let Some(home) = home {
                watching.spawn(agy::follow(home, session.to_string(), events.clone()));
            }
            let mut context = None;
            while let Some(command) = commands.recv().await {
                match command {
                    ToAgent::Context(text) => context = Some(ContentBlock::from(text)),
                    ToAgent::Prompt(mut prompt) => {
                        prompt.splice(0..0, context.take());
                        let request = cx.send_request(PromptRequest::new(session.clone(), prompt));
                        let events = events.clone();
                        // The turn runs beside this loop so it can be cancelled.
                        tokio::spawn(async move {
                            let result = request.block_task().await;
                            // `Exited` says it. A queued prompt sent for the end of the turn would be lost.
                            if result
                                .as_ref()
                                .is_err_and(|e| is_incoming_transport_closed(e) || is_connection_terminated(e))
                            {
                                return;
                            }
                            let result = result.map_err(|e| explain(&e)).map(|r| {
                                let reason = r.stop_reason;
                                _ = events.send(FromAgent::Reported(Box::new(r)));
                                reason
                            });
                            _ = events.send(FromAgent::Turn(result));
                        });
                    }
                    ToAgent::Steer(prompt) => {
                        let request = cx.send_request(UntypedMessage::new(
                            "_session/steering",
                            serde_json::json!({"sessionId": session, "prompt": prompt,
                                "_meta": {"steering": {"idleBehavior": "promptRequired"}}}),
                        )?);
                        let events = events.clone();
                        tokio::spawn(async move {
                            let answer = tokio::time::timeout(STEER_WAIT, request.block_task()).await;
                            let late = |_| Steered::Unsure("it didn't answer".into());
                            _ = events.send(FromAgent::Steered(answer.map_or_else(late, Steered::read)));
                        });
                    }
                    ToAgent::Cancel => cx.send_notification(CancelNotification::new(session.clone()))?,
                    ToAgent::CancelChild(id) => {
                        cx.send_notification(CancelNotification::new(SessionId::from(Arc::<str>::from(id))))?;
                    }
                    ToAgent::Set { id, value } => {
                        let value = SessionConfigOptionValue::ValueId { value: value.into() };
                        let request = SetSessionConfigOptionRequest::new(session.clone(), id, value);
                        let request = cx.send_request(request);
                        let events = events.clone();
                        tokio::spawn(async move {
                            _ = events.send(match request.block_task().await {
                                Ok(r) => FromAgent::Options(r.config_options),
                                Err(e) => FromAgent::Failed(format!("Couldn't change that setting. {}", explain(&e))),
                            });
                        });
                    }
                }
            }
            Ok(())
        })
        .await
}
