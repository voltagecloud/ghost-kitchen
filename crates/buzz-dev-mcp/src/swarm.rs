//! Provider-only MCP personality. It deliberately exposes no shell, generic
//! relay operations or path parameters, and never connects to the tools socket.
use super::*;
use buzz_cli::{CoderSwarm, CoderTask, WorkerRole};
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Role {
    /// Sole writer for the declared owned_paths; do not edit files outside that slice.
    Builder,
    /// Read-only independent verifier; check requirements independently and return defects/diffs.
    Verifier,
    /// Read-only investigator; report grounded findings without editing files.
    Research,
}

impl From<Role> for WorkerRole {
    fn from(role: Role) -> Self {
        match role {
            Role::Builder => WorkerRole::Builder,
            Role::Verifier => WorkerRole::Verifier,
            Role::Research => WorkerRole::Research,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Task {
    /// Registered persona name or public key. Repeating a persona is allowed.
    persona: String,
    /// Self-contained task and expected result, at most 8192 bytes.
    brief: String,
    /// Optional explicit worker role: builder, verifier, or research.
    #[serde(default)]
    role: Option<Role>,
    /// Optional repository-relative paths (no leading '/' or '..'). Builders in
    /// the same swarm cannot overlap owned_paths; verifiers and research
    /// workers may overlap read-only.
    #[serde(default)]
    owned_paths: Vec<String>,
}

impl From<Task> for CoderTask {
    fn from(task: Task) -> Self {
        Self {
            persona: task.persona,
            brief: task.brief,
            role: task.role.map(WorkerRole::from),
            owned_paths: task.owned_paths,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Handoff {
    /// Same-owner agent public key in hex.
    agent: String,
    /// Incoming task event ID in this thread.
    from: String,
    message: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Spawn {
    title: String,
    /// One to eight workers, up to 24000 bytes of briefs in total.
    tasks: Vec<Task>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Add {
    /// Active swarm UUID returned by spawn.
    swarm_id: String,
    /// One to eight additional workers, up to 24000 bytes of briefs in total.
    tasks: Vec<Task>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Target {
    swarm_id: String,
    /// Roster name returned by spawn, e.g. brokkr-2.
    worker: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Message {
    swarm_id: String,
    worker: String,
    message: String,
}

#[derive(Clone)]
struct Swarm {
    client: Arc<CoderSwarm>,
    tool_router: ToolRouter<Self>,
}

fn result(value: Result<serde_json::Value, String>) -> Result<String, ErrorData> {
    value
        .map(|v| v.to_string())
        .map_err(|msg| ErrorData::invalid_request(msg, None))
}

#[tool_router]
impl Swarm {
    #[tool(
        description = "When your owner asks which plugins, tools or connectors you can use, check supported apps on this persona's eligible Codex accounts. Read-only metadata. Compare with your current tools. Does not test permissions or access records."
    )]
    async fn connector_access(&self) -> Result<String, ErrorData> {
        result(self.client.connector_access().await)
    }

    #[tool(
        description = "Hand off owner work to a same-owner agent in this thread. Wait for pickup, not completion. Check unknown outcomes before retrying."
    )]
    async fn handoff(&self, Parameters(p): Parameters<Handoff>) -> Result<String, ErrorData> {
        result(self.client.handoff(p.agent, p.from, p.message).await)
    }

    #[tool(
        description = "Look up your owner's remote Buzz personas by name and find your own public key for duplicate workers. The manager checks registration and account availability at launch."
    )]
    async fn personas(&self) -> Result<String, ErrorData> {
        result(self.client.personas().await)
    }

    #[tool(
        description = "Delegate independent tasks to registered Buzz personas after inspecting read-only. Start minimal and use add later if more parallel work emerges. Set role (builder, verifier, or research) and disjoint owned_paths for builders. Each gets its own routed Sandbox and thread in this channel. Share only channel-safe information. Return the swarm ID and roster."
    )]
    async fn spawn(&self, Parameters(p): Parameters<Spawn>) -> Result<String, ErrorData> {
        result(
            self.client
                .spawn_tasks(p.title, p.tasks.into_iter().map(CoderTask::from).collect())
                .await,
        )
    }

    #[tool(
        description = "Append additional workers to one of your active swarms without over-spawning upfront. Checks active roster names, worker limits, and disjoint builder owned_paths."
    )]
    async fn add(&self, Parameters(p): Parameters<Add>) -> Result<String, ErrorData> {
        result(
            self.client
                .add(
                    p.swarm_id,
                    p.tasks.into_iter().map(CoderTask::from).collect(),
                )
                .await,
        )
    }

    #[tool(
        description = "Check your swarm. Include a worker roster name to read its recent signed replies, even before it exits."
    )]
    async fn status(&self, Parameters(p): Parameters<Target>) -> Result<String, ErrorData> {
        result(self.client.worker(p.swarm_id, p.worker, None).await)
    }

    #[tool(
        description = "Send a follow-up in a running Buzz worker's thread. Read its replies with status."
    )]
    async fn message(&self, Parameters(p): Parameters<Message>) -> Result<String, ErrorData> {
        result(
            self.client
                .worker(p.swarm_id, Some(p.worker), Some(p.message))
                .await,
        )
    }

    #[tool(description = "Cancel one worker by roster name or your whole swarm if omitted.")]
    async fn cancel(&self, Parameters(p): Parameters<Target>) -> Result<String, ErrorData> {
        result(self.client.cancel(p.swarm_id, p.worker).await)
    }
}

#[tool_handler(router=self.tool_router)]
impl ServerHandler for Swarm {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            rmcp::model::Implementation::new("buzz-swarm", env!("CARGO_PKG_VERSION")),
        )
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Reply {
    /// Answer or blocker for the parent. Up to 8192 bytes.
    message: String,
}

#[derive(Clone)]
struct Worker {
    client: Arc<buzz_cli::WorkerReply>,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl Worker {
    #[tool(
        description = "Publish a signed answer, blocker or final result in your assigned worker thread for the parent to read. Return the event ID."
    )]
    async fn reply(&self, Parameters(p): Parameters<Reply>) -> Result<String, ErrorData> {
        result(self.client.reply(p.message).await)
    }
}

#[tool_handler(router=self.tool_router)]
impl ServerHandler for Worker {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            rmcp::model::Implementation::new("buzz-swarm-reply", env!("CARGO_PKG_VERSION")),
        )
    }
}

pub(super) async fn serve(worker: bool) -> Result<(), Box<dyn std::error::Error>> {
    if worker {
        let server = Worker {
            client: Arc::new(
                buzz_cli::WorkerReply::from_env().ok_or("missing managed worker context")?,
            ),
            tool_router: Worker::tool_router(),
        };
        server.serve(stdio()).await?.waiting().await?;
        return Ok(());
    }
    let client = CoderSwarm::from_env().ok_or("missing managed swarm context")?;
    let mut tool_router = Swarm::tool_router();
    if std::env::var("BUZZ_CODER_CONNECTOR_ACCESS").as_deref() != Ok("1") {
        tool_router.remove_route("connector_access");
    }
    let server = Swarm {
        client: Arc::new(client),
        tool_router,
    };
    server.serve(stdio()).await?.waiting().await?;
    Ok(())
}
