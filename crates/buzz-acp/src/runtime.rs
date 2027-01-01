//! Shared agent capabilities. Intake and scheduling belong to each entry point;
//! environment, credentials, adapter settings and prompt equipment belong here.
use crate::{
    build_mcp_servers, config::Config, current_working_directory, git, mcp_env, observer, pool,
    relay, resolve_agent_owner, PromptContext,
};
use anyhow::Result;
use buzz_persona::runtime::AgentCommand;
use std::{collections::HashMap, time::Duration};
use uuid::Uuid;

pub(crate) enum SessionMode {
    Conversation,
    Task,
}

/// Own shared launch resources until all adapter work has been drained.
/// Add new runtime capabilities here, not separately to the CLI entry points.
pub(crate) struct AgentRuntime {
    config: Config,
    _git_environment: git::GitEnvironment,
    mcp_environment: mcp_env::McpEnvironment,
}

impl AgentRuntime {
    pub(crate) fn prepare(mut config: Config) -> Result<Self> {
        let git_environment = git::GitEnvironment::for_config(&mut config)?;
        let mcp_environment = mcp_env::McpEnvironment::seal(build_mcp_servers(&config))?;
        Ok(Self {
            config,
            _git_environment: git_environment,
            mcp_environment,
        })
    }

    pub(crate) fn config(&self) -> &Config {
        &self.config
    }

    pub(crate) fn startup(&self, observer: Option<observer::ObserverHandle>) -> PoolStartup {
        PoolStartup::from_config(&self.config, observer)
    }

    pub(crate) fn prompt_context(
        &self,
        rest: relay::RestClient,
        channels: HashMap<Uuid, relay::ChannelInfo>,
        mode: SessionMode,
    ) -> Result<PromptContext> {
        make_prompt_context(
            &self.config,
            self.mcp_environment.servers.clone(),
            rest,
            channels,
            mode,
        )
    }
}

#[derive(Clone)]
pub(crate) struct PoolStartup {
    pub(crate) agents: u32,
    pub(crate) command: String,
    pub(crate) args: Vec<String>,
    pub(crate) extra_env: Vec<(String, String)>,
    pub(crate) has_generated_codex_config: bool,
    pub(crate) model: Option<String>,
    pub(crate) effort_level: Option<String>,
    pub(crate) observer: Option<observer::ObserverHandle>,
}

impl PoolStartup {
    fn from_config(config: &Config, observer: Option<observer::ObserverHandle>) -> Self {
        Self {
            agents: config.agents,
            command: config.agent_command.clone(),
            args: config.agent_args.clone(),
            extra_env: config.persona_env_vars.clone(),
            has_generated_codex_config: config.has_generated_codex_config,
            model: config.model.clone(),
            effort_level: config.effort_level.clone(),
            observer,
        }
    }
}

fn make_prompt_context(
    config: &Config,
    mcp_servers: Vec<crate::acp::McpServer>,
    rest_client: relay::RestClient,
    channels: HashMap<Uuid, relay::ChannelInfo>,
    mode: SessionMode,
) -> Result<PromptContext> {
    let base_prompt_content = config.base_prompt_content.as_ref();
    let cwd = current_working_directory()?;
    let sharing =
        crate::sharing::Client::from_config(config, &rest_client)?.map(std::sync::Arc::new);
    // Every environment the agent or its tools receive: the inherited harness
    // environment and persona variables, which hold the values sealed into the
    // MCP env file, and the MCP tool environment's inline values.
    // The worker Git helper reads the private account file on demand.
    // Include it in redaction without exporting credentials to child processes.
    let github = std::env::var_os("BUZZ_GIT_SIGNING_KEY")
        .map(std::path::PathBuf::from)
        .and_then(|key| std::fs::read_to_string(key.with_file_name("github-token")).ok())
        .map(|raw| ("GITHUB_TOKEN".to_owned(), raw));
    let transcript_secrets = crate::transcript::Secrets::collect(
        Some(&config.keys),
        std::env::vars()
            .chain(github)
            .chain(config.persona_env_vars.iter().cloned())
            .chain(
                mcp_servers
                    .iter()
                    .flat_map(|server| &server.env)
                    .map(|var| (var.name.clone(), var.value.clone())),
            ),
    );
    let can_delegate = mcp_servers
        .iter()
        .any(|s| s.name == "buzz-swarm" && s.args == ["--swarm"]);
    let can_reply = mcp_servers
        .iter()
        .any(|s| s.name == "buzz-swarm" && s.args == ["--swarm-reply"]);
    let progress = crate::progress::Reporter::from_rest(&rest_client);
    Ok(PromptContext {
        #[cfg(unix)]
        job_usage: None,
        callback_scope: crate::job_notifications::CallbackScope::from_config(
            config.bound_session.as_ref(),
        ),
        mcp_servers,
        initial_message: config.initial_message.clone(),
        idle_timeout: Duration::from_secs(config.idle_timeout_secs),
        max_turn_duration: Duration::from_secs(config.max_turn_duration_secs),
        turn_liveness_interval: Duration::from_secs(config.turn_liveness_secs),
        dedup_mode: config.dedup_mode,
        system_prompt: config.system_prompt.clone(),
        session_title: config.session_title.clone(),
        team_instructions: {
            let mut team = if sharing.is_some() && config.sharing_manager.is_none() {
                Some(format!("{}\n\nOnly verified same-owner handoffs and their returns can wake this account alongside owner requests. Return your result with `buzz agents return --from <incoming-handoff-event-id> --message '<result>'` once.", config.team_instructions.as_deref().unwrap_or("")))
            } else if sharing.is_some() && can_delegate {
                Some(format!("{}\n\nWhen you finish a handoff, use `buzz agents return --from <incoming-event-id> --message '<result>'` once. A plain mention does not wake the sender. Sharing preserves the original requester and grants no owner lifecycle rights.", config.team_instructions.as_deref().unwrap_or("")))
            } else if sharing.is_some() {
                Some(format!("{}\n\nTo delegate to another shared agent, use `buzz agents handoff <agent-pubkey> --from <incoming-event-id> --message '<task>'`. Use the current incoming task's event ID. Delegate specific work or reviews; avoid acknowledgement loops. When you finish work another agent handed you, report the result with `buzz agents return --from <incoming-event-id> --message '<result>'`, which wakes that agent; a plain @mention of an agent does not. Each handoff returns once. Sharing preserves the original requester and does not confer owner lifecycle rights.",config.team_instructions.as_deref().unwrap_or("")))
            } else {
                config.team_instructions.clone()
            };
            if can_delegate && sharing.is_some() {
                team.get_or_insert_default().push_str("\n\nFor ordinary same-owner handoffs in this thread, use the buzz-swarm handoff tool with agent (hex), from (incoming task ID), and message. Do not fall back to a CLI handoff or a mention for this task. Only a picked_up receipt confirms pickup. Report refusals and unknowns accurately.");
            }
            if can_delegate {
                team.get_or_insert_default().push_str("\n\nUse the buzz-swarm MCP tools to delegate independent tasks to other registered Buzz personas or duplicate workers. Before calling spawn, inspect the task read-only and plan the split: stay single-agent unless deliverables separate cleanly into disjoint paths. Start minimal and use add later only if more parallel work emerges. Use personas to find workers, then spawn with an explicit role (builder, verifier, or research), disjoint owned_paths for every builder, and a focused brief with a distinct deliverable for each. Prefer one builder plus one independent verifier over competing builders on coupled changes. Use status with a roster name for replies, message for follow-ups, and cancel to stop workers you no longer need. Worker threads are visible to the channel. Keep credentials private. You own the final integration and job outcome.");
            }
            if can_reply {
                team.get_or_insert_default().push_str("\n\nFor this delegated thread, use the buzz-swarm reply tool to publish each answer, blocker and final result. This supersedes the ordinary messages send instruction. Your shell has no Buzz signing key. Verify the receipt before finishing.");
            }
            if config.no_base_prompt {
                if let Some(swarm) = &config.swarm_context {
                    let section = render_swarm_worker_section(swarm);
                    team = Some(match team {
                        Some(existing) if !existing.trim().is_empty() => {
                            format!("{existing}\n\n{section}")
                        }
                        _ => section,
                    });
                }
            }
            team
        },
        base_prompt: if config.no_base_prompt {
            None
        } else {
            // Build standing context once under the configured policy, before
            // any session/new. Both modern ACP and legacy first-turn framing
            // consume this same assembled base (including custom base files).
            let base = base_prompt_content
                .map(String::as_str)
                .unwrap_or(include_str!("base_prompt.md"));
            // Hosted workers use a shorter base file. Give both paths the key
            // from this runtime, independent of display name and Git author.
            let base = format!(
                "{base}\n\n## Git commits\n\n\
                 Keep the configured Git author and signing key. Follow the repository's sign-off rules. \
                 For your own work, pass `--trailer 'Agent-Pubkey: {}'` to `git commit`. \
                 Keep this trailer when squashing. Never add an agent as a co-author or invent an email address. \
                 Preserve legitimate human co-authors.",
                config.keys.public_key().to_hex()
            );
            let mut assembled = if matches!(mode, SessionMode::Task) {
                format!("{base}\n\n{}", include_str!("session_model_task.md"))
            } else {
                config.session_policy.append_session_model(&base)
            };
            if let Some(swarm) = &config.swarm_context {
                assembled.push_str("\n\n");
                assembled.push_str(&render_swarm_worker_section(swarm));
            }
            Some(assembled)
        },
        heartbeat_prompt: config.heartbeat_prompt.clone(),
        cwd,
        rest_client: rest_client.clone(),
        channel_info: pool::ChannelInfoResolver::new(channels, rest_client),
        context_message_limit: config.context_message_limit,
        max_turns_per_session: config.max_turns_per_session,
        permission_mode: config.permission_mode,
        agent_keys: config.keys.clone(),
        agent_owner_pubkey: resolve_agent_owner(config)
            .as_deref()
            .and_then(|hex| nostr::PublicKey::from_hex(hex).ok()),
        progress,
        memory_enabled: config.memory_enabled,
        shared_memory_enabled: config.shared_memory_enabled,
        sharing,
        gateways: None,
        coder_parent: None,
        transcript_secrets: std::sync::Arc::new(transcript_secrets),
        transcript_tasks: Default::default(),
        harness_name: AgentCommand::new(&config.agent_command)
            .identity()
            .to_owned(),
        relay_url: config.relay_url.clone(),
    })
}

pub(crate) fn render_swarm_worker_section(swarm: &crate::config::SwarmContext) -> String {
    use buzz_session_control::swarm::WorkerRole;

    let mut attrs: Vec<(&str, &str)> = vec![
        ("id", swarm.swarm_id.as_str()),
        ("worker", swarm.worker.as_str()),
    ];
    if let Some(parent) = swarm.parent_thread_root.as_deref() {
        attrs.push(("parent_thread", parent));
    }
    if let Some(role) = swarm.role {
        attrs.push(("role", role.as_str()));
    }
    let mut lines = vec![format!(
        "You are running as worker `{}` in a coordinated Ghost Kitchen swarm.",
        swarm.worker
    )];
    match swarm.role {
        Some(WorkerRole::Builder) => {
            lines.push(
                "Role: `builder`. You are the sole writer for your assigned slice; do not modify files outside your owned paths."
                    .into(),
            );
        }
        Some(WorkerRole::Verifier) => {
            lines.push(
                "Role: `verifier` (read-only). First derive the required behavior and edge cases independently from the task requirements before reading the builder's changes, then verify every requirement and report concrete failing cases, gaps, or diffs without editing builder-owned files."
                    .into(),
            );
        }
        Some(WorkerRole::Research) => {
            lines.push(
                "Role: `research` (read-only). Investigate and return grounded findings with exact paths and symbols without modifying repository files."
                    .into(),
            );
        }
        None => {
            lines.push("Focus strictly on the task slice assigned in this thread.".into());
        }
    }
    if !swarm.owned_paths.is_empty() {
        let label = match swarm.role {
            Some(WorkerRole::Verifier | WorkerRole::Research) => "Assigned focus paths (read-only)",
            _ => "Exclusive owned paths (sole writer)",
        };
        lines.push(format!("{label}: {}", swarm.owned_paths.join(", ")));
    }
    lines.push(format!(
        "Prefix your final result message with `[{}]` and include your concrete deliverable (PR link, branch, findings, or blocker).",
        swarm.worker
    ));
    lines
        .push("Do not wake unrelated personas or modify files outside your assigned slice.".into());
    let body = lines.join("\n");
    crate::prompt_framing::semantic_section_with_attributes("swarm-worker", &attrs, &body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SwarmContext;

    #[tokio::test]
    async fn developer_profile_prefers_session_bound_handoffs_only_with_a_signer() {
        let mut config = crate::build_mcp_servers_tests::test_config();
        config.account_continuation = false;
        config.sharing_manager = Some(nostr::Keys::generate().public_key());
        config.bound_session = Some(crate::config::BoundSession::Thread {
            channel_id: Uuid::new_v4(),
            thread_root: "1".repeat(64),
        });
        let auth = buzz_sdk::nip_oa::compute_auth_tag(
            &nostr::Keys::generate(),
            &config.keys.public_key(),
            "",
        )
        .unwrap();
        let rest = relay::RestClient {
            http: reqwest::Client::new(),
            base_url: "http://localhost".into(),
            keys: config.keys.clone(),
            auth_tag_json: Some(auth.clone()),
        };
        for signed in [true, false] {
            let servers = crate::mcp_servers_with_env(&config, |name| match name {
                "BUZZ_AUTH_TAG" => Some(auth.clone()),
                "BUZZ_CODER_SECRET" | "BUZZ_CODER_MANAGER" if signed => Some("fixture".into()),
                _ => None,
            });
            let ctx = make_prompt_context(
                &config,
                servers,
                rest.clone(),
                HashMap::new(),
                SessionMode::Conversation,
            )
            .unwrap();
            let team = ctx.team_instructions.unwrap();
            assert_eq!(team.contains("buzz-swarm handoff"), signed);
            assert_eq!(team.contains("buzz agents handoff"), !signed);
            assert!(team.contains("buzz agents return"));
            if signed {
                assert!(team.contains("inspect the task read-only"));
                assert!(team.contains("use add later"));
                assert!(team.contains("disjoint owned_paths"));
            }
        }
    }

    #[test]
    fn swarm_worker_section_renders_roles_and_owned_paths() {
        let swarm_id = "11111111-2222-4333-8444-555555555555";
        let builder = SwarmContext::from_raw_with_scope(
            Some(swarm_id),
            Some("brokkr-1"),
            None,
            Some("builder"),
            Some(r#"["./crates/buzz-acp/","crates/buzz-cli"]"#),
        )
        .unwrap();
        let rendered = render_swarm_worker_section(&builder);
        assert!(rendered.contains("role=\"builder\""));
        assert!(rendered.contains("sole writer for your assigned slice"));
        assert!(rendered
            .contains("Exclusive owned paths (sole writer): crates/buzz-acp, crates/buzz-cli"));

        let verifier = SwarmContext::from_raw_with_scope(
            Some(swarm_id),
            Some("tyr-1"),
            None,
            Some("verifier"),
            Some(r#"["crates/buzz-acp"]"#),
        )
        .unwrap();
        let rendered_v = render_swarm_worker_section(&verifier);
        assert!(rendered_v.contains("role=\"verifier\""));
        assert!(rendered_v.contains("derive the required behavior and edge cases independently"));
        assert!(rendered_v.contains("Assigned focus paths (read-only): crates/buzz-acp"));

        let research = SwarmContext::from_raw_with_scope(
            Some(swarm_id),
            Some("mimir-1"),
            None,
            Some("research"),
            None,
        )
        .unwrap();
        let rendered_r = render_swarm_worker_section(&research);
        assert!(rendered_r.contains("role=\"research\""));
        assert!(rendered_r.contains("without modifying repository files"));
    }

    #[test]
    fn swarm_worker_section_renders_bounded_roster_context() {
        let ctx = SwarmContext::from_raw(
            Some("11111111-2222-4333-8444-555555555555"),
            Some("brokkr-2"),
            Some(&"a".repeat(64)),
        )
        .unwrap();
        let rendered = render_swarm_worker_section(&ctx);
        assert!(rendered.starts_with(
            "<swarm-worker id=\"11111111-2222-4333-8444-555555555555\" worker=\"brokkr-2\" parent_thread=\""
        ));
        assert!(rendered.contains("Prefix your final result message with `[brokkr-2]`"));
        assert!(rendered.ends_with("</swarm-worker>"));
    }

    #[test]
    fn swarm_context_rejects_malformed_env_values() {
        assert!(SwarmContext::from_raw(Some("bad-uuid"), Some("brokkr-1"), None).is_none());
        assert!(SwarmContext::from_raw(
            Some("11111111-2222-4333-8444-555555555555"),
            Some("Brokkr"),
            None,
        )
        .is_none());
    }
}
