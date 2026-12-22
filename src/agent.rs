//! Runs one ACP agent and turns its traffic into events for the UI.

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, Client, Error,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo, Responder,
        schema::{
            CancelNotification, ClientCapabilities, ContentBlock, CreateElicitationRequest, CreateElicitationResponse,
            ElicitationAcceptAction, ElicitationAction, ElicitationCapabilities, ElicitationContentValue,
            ElicitationFormCapabilities, ElicitationMode, Implementation, InitializeRequest, LoadSessionRequest,
            McpServer, NewSessionRequest, PromptRequest, PromptResponse, RequestPermissionOutcome,
            RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome, SessionConfigOption,
            SessionConfigOptionValue, SessionId, SessionNotification, SessionUpdate, SetSessionConfigOptionRequest,
            StopReason,
        },
    },
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::{attach::Found, config::AgentConfig, text::clean};

pub enum ToAgent {
    Prompt(Vec<ContentBlock>),
    /// Goes ahead of the next prompt, as a block of its own.
    Context(String),
    Cancel,
    Set {
        id: String,
        value: String,
    },
}

pub type Answers = BTreeMap<String, ElicitationContentValue>;
/// Answers a request from the agent. `None` cancels it.
pub type Reply<T> = Box<dyn FnOnce(Option<T>) + Send>;

pub enum FromAgent {
    /// Whether the agent takes images. Comes before `Ready`.
    Images(bool),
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

fn explain(e: &Error) -> String {
    let detail = e.data.as_ref().map(|d| d.as_str().map_or_else(|| d.to_string(), str::to_owned));
    clean(&match detail {
        Some(d) if !d.is_empty() => format!("{}: {d}", e.message),
        _ => e.message.clone(),
    })
}

/// Runs until the UI drops `commands` or the agent exits.
pub async fn run(
    config: AgentConfig,
    cwd: PathBuf,
    resume: Option<String>,
    tools: Option<McpServer>,
    commands: UnboundedReceiver<ToAgent>,
    events: UnboundedSender<FromAgent>,
) {
    let result = connect(config, cwd, resume, tools, commands, events.clone()).await;
    _ = events.send(FromAgent::Exited(result.err().map(|e| explain(&e))));
}

async fn connect(
    config: AgentConfig,
    cwd: PathBuf,
    resume: Option<String>,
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
    let (updates, permissions, questions) = (events.clone(), events.clone(), events.clone());
    Client
        .v1()
        .name("booth")
        .on_receive_notification(
            async move |n: SessionNotification, _cx| {
                _ = updates.send(FromAgent::Update(Box::new(n.update)));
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
                _ = permissions.send(FromAgent::Permission(Box::new(r), reply));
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
                _ = questions.send(FromAgent::Question { message: clean(&r.message), schema, reply });
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(agent, async move |cx: ConnectionTo<Agent>| {
            let elicitation = ElicitationCapabilities::new().form(ElicitationFormCapabilities::new());
            let about = cx
                .send_request(
                    InitializeRequest::new(ProtocolVersion::V1)
                        .client_capabilities(ClientCapabilities::new().elicitation(elicitation))
                        .client_info(Implementation::new("booth", env!("CARGO_PKG_VERSION"))),
                )
                .block_task()
                .await?;
            _ = events.send(FromAgent::Images(about.agent_capabilities.prompt_capabilities.image));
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
                    (r.session_id, r.config_options)
                }
            };
            _ = events.send(FromAgent::Ready { session: session.to_string(), options: options.unwrap_or_default() });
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
                            let result = request.block_task().await.map_err(|e| explain(&e)).map(|r| {
                                let reason = r.stop_reason;
                                _ = events.send(FromAgent::Reported(Box::new(r)));
                                reason
                            });
                            _ = events.send(FromAgent::Turn(result));
                        });
                    }
                    ToAgent::Cancel => cx.send_notification(CancelNotification::new(session.clone()))?,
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
