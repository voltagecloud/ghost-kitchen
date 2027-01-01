//! `buzz paseo import-team`: create a `buzz-team-snapshot`'s personas as
//! Remote workspace agents, as the Buzz app does, without the app.
//!
//! For each member: a new agent key and the owner's NIP-OA attestation, the
//! agent's kind 0 profile, and the owner's kind 30177 listing. Then the agents
//! join a private team channel, and each gets one agent-signed `deploy` bound
//! to a welcome thread there. That deploy saves the manager registration that
//! later mentions launch from, in any channel the agent joins.
//!
//! Progress is journaled before every relay write, so a rerun resumes and
//! never mints a second identity for a member. The journal holds the agent
//! keys; like the app's headless key files, it is readable only by its owner.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use buzz_session_control::Op;
use nostr::nips::nip19::ToBech32;
use nostr::{EventBuilder, Keys, Kind, PublicKey, Tag};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use super::Manager;
use crate::client::BuzzClient;
use crate::error::{AddRefusal, CliError};

/// The app's listing kind and runtime for Remote workspace agents.
const LISTING_KIND: u16 = 30177;
const REMOTE_RUNTIME: &str = "voltage.remote-workspace/sandbox";
/// The app migrates at most this many agents per batch.
const MAX_MEMBERS: usize = 32;
/// A deploy starts a Sandbox; the manager answers once it is running.
const DEPLOY_BUDGET: Duration = Duration::from_secs(600);
const MAX_AVATAR_BYTES: usize = 4 * 1024 * 1024;

/// A remote harness, as the app's Remote workspace runtimes define it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Harness {
    pub id: &'static str,
    command: &'static str,
    /// The variable carrying the startup model.
    model_env: &'static str,
    default_env: &'static [(&'static str, &'static str)],
}

const CLAUDE: Harness = Harness {
    id: "claude",
    command: "claude-agent-acp",
    model_env: "ANTHROPIC_MODEL",
    default_env: &[],
};
const CODEX: Harness = Harness {
    id: "codex",
    command: "codex-acp",
    model_env: "BUZZ_ACP_MODEL",
    default_env: &[],
};
/// Gemini through the Antigravity CLI's ACP server (`agy acp`, the
/// default arguments buzz-acp supplies for `agy`).
const GEMINI: Harness = Harness {
    id: "gemini",
    command: "agy",
    model_env: "BUZZ_ACP_MODEL",
    default_env: &[],
};
/// Grok through Grok Build CLI's ACP server (`grok agent --always-approve --no-leader stdio`,
/// the default arguments buzz-acp supplies for `grok`).
const GROK: Harness = Harness {
    id: "grok",
    command: "grok",
    model_env: "BUZZ_ACP_MODEL",
    default_env: &[],
};
const BUZZ_AGENT: Harness = Harness {
    id: "buzz-agent",
    command: "buzz-agent",
    model_env: "BUZZ_AGENT_MODEL",
    default_env: &[("MCP_HOOK_SERVERS", "*")],
};

/// The harness for a snapshot runtime (`codex-voltage`, `claude`, ...), or
/// Claude Code when the runtime names none of them.
pub(super) fn harness(runtime: &str) -> Harness {
    let runtime = runtime.to_ascii_lowercase();
    if runtime.contains("codex") {
        CODEX
    } else if runtime.contains("buzz-agent") {
        BUZZ_AGENT
    } else if runtime.contains("gemini") {
        GEMINI
    } else if runtime.contains("grok") {
        GROK
    } else {
        CLAUDE
    }
}

/// One persona from the snapshot.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Member {
    pub name: String,
    pub runtime: String,
    pub instructions: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub about: Option<String>,
    pub avatar: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Team {
    pub name: String,
    pub instructions: String,
    pub members: Vec<Member>,
}

#[derive(Deserialize)]
struct TeamSnapshot {
    format: String,
    version: u32,
    team: SnapshotTeam,
    members: Vec<SnapshotMember>,
}

#[derive(Deserialize)]
struct SnapshotTeam {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    instructions: Option<String>,
}

#[derive(Deserialize)]
struct SnapshotMember {
    #[serde(default)]
    profile: Option<SnapshotMemberProfile>,
    #[serde(default)]
    definition: Option<SnapshotMemberDefinition>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotMemberProfile {
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    about: Option<String>,
    #[serde(default)]
    avatar_data_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotMemberDefinition {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    runtime: Option<String>,
    #[serde(default)]
    system_prompt: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
}

fn non_empty_trimmed(value: Option<String>) -> Option<String> {
    value
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// Parse a developer handle before any import writes.
pub(super) fn name_prefix(handle: &str) -> Result<String, String> {
    if handle.is_empty()
        || handle.len() > 39
        || handle.starts_with('-')
        || handle.ends_with('-')
        || !handle
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err("use a handle of 1–39 letters, digits or internal hyphens".into());
    }
    Ok(handle.to_ascii_lowercase())
}

/// Parse a `buzz-team-snapshot` export. Apply the same prefix to every durable name.
pub(super) fn parse_snapshot(text: &str, prefix: Option<&str>) -> Result<Team, CliError> {
    let invalid = |why: &str| CliError::Usage(format!("not a Buzz team snapshot: {why}"));
    let apply_prefix = |name: String| match prefix {
        Some(handle) => format!("{handle}-{name}"),
        None => name,
    };
    let snapshot: TeamSnapshot = serde_json::from_str(text).map_err(|_| invalid("invalid JSON"))?;
    if snapshot.format != "buzz-team-snapshot" || snapshot.version != 1 {
        return Err(invalid("expected format buzz-team-snapshot, version 1"));
    }
    let name =
        non_empty_trimmed(snapshot.team.name).ok_or_else(|| invalid("the team has no name"))?;
    let members = snapshot
        .members
        .into_iter()
        .map(|member| {
            let profile = member.profile;
            let definition = member.definition;
            let name = non_empty_trimmed(profile.as_ref().and_then(|p| p.display_name.clone()))
                .or_else(|| non_empty_trimmed(definition.as_ref().and_then(|d| d.name.clone())))
                .ok_or_else(|| invalid("a member has no name"))?;
            let avatar =
                non_empty_trimmed(profile.as_ref().and_then(|p| p.avatar_data_url.clone()))
                    .map(|url| decode_avatar(&url))
                    .transpose()?;
            let model = non_empty_trimmed(definition.as_ref().and_then(|d| d.model.clone()));
            if model
                .as_ref()
                .is_some_and(|value| value.len() > 256 || value.chars().any(char::is_control))
            {
                return Err(invalid("invalid member model"));
            }
            let effort = non_empty_trimmed(definition.as_ref().and_then(|d| d.effort.clone()));
            if effort
                .as_deref()
                .is_some_and(|value| !matches!(value, "low" | "medium" | "high" | "xhigh" | "max"))
            {
                return Err(invalid("unsupported member effort"));
            }
            Ok(Member {
                name: apply_prefix(name),
                runtime: non_empty_trimmed(definition.as_ref().and_then(|d| d.runtime.clone()))
                    .unwrap_or_default(),
                instructions: non_empty_trimmed(
                    definition.as_ref().and_then(|d| d.system_prompt.clone()),
                )
                .unwrap_or_default(),
                model,
                effort,
                about: non_empty_trimmed(profile.and_then(|p| p.about)),
                avatar,
            })
        })
        .collect::<Result<Vec<_>, CliError>>()?;
    if members.is_empty() || members.len() > MAX_MEMBERS {
        return Err(invalid(&format!("a team needs 1 to {MAX_MEMBERS} members")));
    }
    let mut names: Vec<String> = members
        .iter()
        .map(|member| member.name.to_lowercase())
        .collect();
    names.sort_unstable();
    if names.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(invalid("two members share a name"));
    }
    Ok(Team {
        name: apply_prefix(name),
        instructions: non_empty_trimmed(snapshot.team.instructions).unwrap_or_default(),
        members,
    })
}

fn decode_avatar(url: &str) -> Result<Vec<u8>, CliError> {
    let invalid = || CliError::Usage("not a Buzz team snapshot: invalid avatar".into());
    let data = url
        .strip_prefix("data:image/png;base64,")
        .ok_or_else(invalid)?;
    let bytes = STANDARD.decode(data).map_err(|_| invalid())?;
    if bytes.len() > MAX_AVATAR_BYTES {
        return Err(invalid());
    }
    Ok(bytes)
}

/// The app's team section for agent `me`: the roster by name and npub, and
/// the team's instructions.
pub(super) fn team_prompt(team: &Team, roster: &[(String, PublicKey)], me: &PublicKey) -> String {
    let mut lines = vec![
        "<team>".to_owned(),
        format!(
            "You are on the team {}. Its members, you included:",
            Value::from(team.name.as_str())
        ),
    ];
    for (name, pubkey) in roster {
        let npub = pubkey.to_bech32().unwrap_or_else(|_| pubkey.to_hex());
        let you = if pubkey == me { ", you" } else { "" };
        lines.push(format!("- {name} ({npub}, hex: {}){you}", pubkey.to_hex()));
    }
    lines.push("For agent-to-agent tasks, use buzz agents handoff with the target hex key and incoming task event ID.".into());
    let instructions = team.instructions.trim();
    if !instructions.is_empty() {
        lines.push("<team-instructions>".into());
        lines.push(instructions.to_owned());
        lines.push("</team-instructions>".into());
    }
    lines.push("</team>".into());
    lines.join("\n")
}

/// The launch the app builds for a Remote workspace agent
/// (`remote_workspace::config::Config::spec`).
pub(super) fn launch(
    member: &Member,
    harness: Harness,
    model: Option<&str>,
    team_prompt: &str,
    owner: &PublicKey,
) -> Value {
    let mut policy_env: BTreeMap<String, String> = harness
        .default_env
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    let mut set = |key: &str, value: &str| policy_env.insert(key.to_owned(), value.to_owned());
    set("BUZZ_ACP_RELAY_OBSERVER", "true");
    set("BUZZ_ACP_LAZY_POOL", "true");
    set("BUZZ_ACP_AGENTS", "1");
    set("BUZZ_ACP_SESSION_POLICY", "thread");
    if !member.instructions.is_empty() {
        set("BUZZ_ACP_SYSTEM_PROMPT", &member.instructions);
    }
    if let Some(effort) = &member.effort {
        set("BUZZ_ACP_EFFORT_LEVEL", effort);
    }
    if let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) {
        set(harness.model_env, model);
    }
    let title: String = member.name.chars().filter(|c| !c.is_control()).collect();
    set("BUZZ_ACP_SESSION_TITLE", title.trim());
    set("BUZZ_ACP_DISPLAY_NAME", title.trim());
    if !team_prompt.is_empty() {
        set("BUZZ_ACP_TEAM_INSTRUCTIONS", team_prompt);
    }
    json!({
        "command": harness.command,
        "args": [],
        "env": {},
        "policy_env": policy_env,
        "owner_pubkey": owner.to_hex(),
    })
}

#[path = "worker_channels.rs"]
mod worker_channels;

#[path = "agent_settings.rs"]
pub(super) mod agent_settings;

/// The first channel's sharing initialization. Absent for private and older imports.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum InitialSharing {
    Pending,
    Shared,
    Private,
}

/// Pending deploy metadata persisted while a member's deploy outcome is unknown.
#[derive(Debug, Clone, PartialEq)]
struct PendingDeploy {
    welcome: nostr::Event,
    request_id: String,
    pending_launch: Option<Value>,
}

/// Strongly-typed deploy lifecycle phase derived from [`Entry`]'s persisted
/// journal fields, replacing ad-hoc 4-boolean inspection during team import.
#[derive(Debug, Clone, PartialEq)]
enum MemberDeployPhase {
    Unpublished,
    ProfilePublished,
    Listed,
    JoinedChannel,
    Deploying(Box<PendingDeploy>),
    Deployed,
}

impl MemberDeployPhase {
    fn is_profile_published(&self) -> bool {
        !matches!(self, Self::Unpublished)
    }

    fn is_listed(&self) -> bool {
        !matches!(self, Self::Unpublished | Self::ProfilePublished)
    }

    fn is_joined(&self) -> bool {
        matches!(
            self,
            Self::JoinedChannel | Self::Deploying(_) | Self::Deployed
        )
    }

    fn is_deployed(&self) -> bool {
        matches!(self, Self::Deployed)
    }
}

/// One member's identity and progress. Saved before each relay write.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct Entry {
    pub name: String,
    pub pubkey: String,
    pub nsec: String,
    pub auth_tag: String,
    #[serde(default)]
    pub profile: bool,
    #[serde(default)]
    pub listed: bool,
    #[serde(default)]
    pub joined: bool,
    /// Extra channel memberships requested when this identity was first created.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pending_channels: BTreeSet<Uuid>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pending_shares: BTreeSet<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    initial_sharing: Option<InitialSharing>,
    #[serde(default)]
    pub deployed: bool,
    #[serde(default)]
    pub runtime: Option<String>,
    /// Preserve the launch body while the manager's result is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_launch: Option<Value>,
    /// The signed welcome its deploy is bound to, saved before it is posted,
    /// so a retry reuses the same thread instead of starting another.
    #[serde(default)]
    pub welcome: Option<Value>,
    /// The deploy's request ID, reused on retry so the manager replays its
    /// first answer instead of starting a second Sandbox.
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(skip)]
    settings: agent_settings::State,
}

impl Entry {
    /// Project this entry's persisted flags and pending deploy metadata into
    /// its canonical [`MemberDeployPhase`].
    fn deploy_phase(&self, journal_path: &Path) -> Result<MemberDeployPhase, CliError> {
        if self.deployed {
            return Ok(MemberDeployPhase::Deployed);
        }
        if !self.profile {
            return Ok(MemberDeployPhase::Unpublished);
        }
        if !self.listed {
            return Ok(MemberDeployPhase::ProfilePublished);
        }
        if !self.joined {
            return Ok(MemberDeployPhase::Listed);
        }
        match (&self.welcome, &self.request_id) {
            (Some(welcome), Some(request_id)) if !request_id.is_empty() => {
                let welcome: nostr::Event =
                    serde_json::from_value(welcome.clone()).map_err(|_| {
                        CliError::Other(format!(
                            "{} holds an invalid welcome",
                            journal_path.display()
                        ))
                    })?;
                Ok(MemberDeployPhase::Deploying(Box::new(PendingDeploy {
                    welcome,
                    request_id: request_id.clone(),
                    pending_launch: self.pending_launch.clone(),
                })))
            }
            (None, None) if self.pending_launch.is_none() => Ok(MemberDeployPhase::JoinedChannel),
            _ => Err(CliError::Other(format!(
                "{} has incomplete deploy intent for {}; refusing to overwrite journal",
                journal_path.display(),
                self.name
            ))),
        }
    }

    fn mark_profile_published(&mut self) {
        self.profile = true;
    }

    fn mark_listed(&mut self) {
        self.listed = true;
    }

    fn mark_joined(&mut self) {
        self.joined = true;
    }

    fn record_deploy_intent(
        &mut self,
        welcome: &nostr::Event,
        request_id: String,
    ) -> Result<(), CliError> {
        self.welcome =
            Some(serde_json::to_value(welcome).map_err(|error| {
                CliError::Other(format!("could not record the welcome: {error}"))
            })?);
        self.request_id = Some(request_id);
        Ok(())
    }

    fn mark_deployed(&mut self) {
        self.deployed = true;
        self.pending_launch = None;
    }
}

#[derive(Serialize)]
struct DeployedAgent {
    name: String,
    pubkey: String,
}

#[derive(Serialize)]
struct AgentListingContent<'a> {
    parallelism: u32,
    respond_to: &'static str,
    name: &'a str,
}

#[derive(Serialize)]
struct AgentProfileContent<'a> {
    name: &'a str,
    display_name: &'a str,
    bot: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    about: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    picture: Option<String>,
}

#[derive(Serialize)]
struct ImportAgentReport {
    name: String,
    pubkey: String,
    harness: String,
    deployed: bool,
    shared: bool,
}

#[derive(Serialize)]
struct ImportFailure {
    name: String,
    error: String,
}

#[derive(Serialize)]
struct ImportWarning {
    name: String,
    paseo_sync: Value,
}

#[derive(Serialize)]
struct PendingChannelFailure {
    channel_id: Uuid,
    name: String,
    error: String,
}

#[derive(Serialize)]
struct ImportReport {
    team: String,
    channel_id: Uuid,
    agents: Vec<ImportAgentReport>,
    failed: Vec<ImportFailure>,
    pending_channel_count: usize,
    pending_channels: Vec<PendingChannelFailure>,
    warnings: Vec<ImportWarning>,
    journal: String,
}

#[derive(Deserialize)]
struct ImportOutcomeView {
    #[serde(default)]
    failed: Vec<Value>,
    #[serde(default)]
    pending_channel_count: u64,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
pub(super) struct Journal {
    #[serde(default)]
    pub manager: Option<String>,
    pub team: String,
    pub relay: String,
    pub owner: String,
    /// Chosen and saved before the channel is created.
    #[serde(default)]
    pub channel_id: Option<Uuid>,
    /// Whether the relay accepted the channel's creation.
    #[serde(default)]
    pub channel_created: bool,
    #[serde(default)]
    pub members: Vec<Entry>,
}

/// An exclusive lock on one journal for a whole import: two imports of the
/// same team would otherwise mint competing identities.
struct JournalLock {
    sentinel: PathBuf,
    _advisory: std::fs::File,
}

impl JournalLock {
    fn acquire(journal: &Path) -> Result<Self, CliError> {
        use std::io::{Read, Write};
        let sentinel = journal.with_extension("lock");
        if let Some(directory) = sentinel.parent() {
            std::fs::create_dir_all(directory)
                .map_err(|_| CliError::Other("could not create journal directory".into()))?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let advisory = options
            .open(journal.with_extension("advisory"))
            .map_err(|_| CliError::Other("could not open journal lock".into()))?;
        fs2::FileExt::try_lock_exclusive(&advisory).map_err(|_| {
            CliError::Conflict(
                "another import or agent settings operation is running; wait and retry".into(),
            )
        })?;
        match std::fs::File::open(&sentinel) {
            Ok(file) => {
                let mut marker = String::new();
                file.take(128)
                    .read_to_string(&mut marker)
                    .map_err(|_| CliError::Other("could not inspect journal lock".into()))?;
                if marker != "buzz-advisory-lock-v1\n" {
                    return Err(CliError::Conflict(format!("a legacy import lock remains; reconcile any running import before removing {}", sentinel.display())));
                }
                std::fs::remove_file(&sentinel)
                    .map_err(|_| CliError::Other("could not recover journal lock".into()))?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(CliError::Other("could not inspect journal lock".into())),
        }
        // Publish a complete marker atomically. A killed write must never leave
        // an empty sentinel indistinguishable from a live legacy import.
        let next = journal.with_extension("lock-next");
        let mut sentinel_options = std::fs::OpenOptions::new();
        sentinel_options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut sentinel_options, 0o600);
        let mut file = sentinel_options
            .open(&next)
            .map_err(|_| CliError::Other("could not prepare journal lock".into()))?;
        file.write_all(b"buzz-advisory-lock-v1\n")
            .and_then(|_| file.sync_all())
            .map_err(|_| CliError::Other("could not persist journal lock".into()))?;
        let published = std::fs::hard_link(&next, &sentinel);
        let _ = std::fs::remove_file(&next);
        published
            .map_err(|_| CliError::Conflict("another import acquired the journal; retry".into()))?;
        Ok(Self {
            sentinel,
            _advisory: advisory,
        })
    }
}

impl Drop for JournalLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.sentinel);
    }
}

impl Journal {
    /// The journal file for one team on one relay and owner.
    pub(super) fn path(directory: &Path, team: &str, relay: &str, owner: &str) -> PathBuf {
        let slug: String = team
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let host = relay
            .split("://")
            .nth(1)
            .unwrap_or(relay)
            .split('/')
            .next()
            .unwrap_or_default()
            .replace(':', "-");
        directory.join(format!(
            "{slug}.{host}.{}.json",
            &owner[..owner.len().min(8)]
        ))
    }

    pub(super) fn load(path: &Path) -> Result<Option<Self>, CliError> {
        use std::io::Read;
        let failed = |error| CliError::Other(format!("could not read {}: {error}", path.display()));
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(failed(error)),
        };
        let mut text = String::new();
        file.take(super::MAX_SNAPSHOT_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(failed)?;
        if text.len() as u64 > super::MAX_SNAPSHOT_BYTES {
            return Err(CliError::Other(format!("{} is too large", path.display())));
        }
        serde_json::from_str(&text).map(Some).map_err(|_| {
            CliError::Other(format!("{} is corrupt; fix or remove it", path.display()))
        })
    }

    /// Write atomically, readable only by the owner.
    fn save(&self, path: &Path) -> Result<(), CliError> {
        let failed = |error: std::io::Error| {
            CliError::Other(format!("could not save {}: {error}", path.display()))
        };
        let directory = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(directory).map_err(failed)?;
        let text = serde_json::to_vec_pretty(self)
            .map_err(|error| CliError::Other(format!("could not encode the journal: {error}")))?;
        let temporary = path.with_extension("json.tmp");
        {
            use std::io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(&temporary).map_err(failed)?;
            file.write_all(&text).map_err(failed)?;
            file.sync_all().map_err(failed)?;
        }
        std::fs::rename(&temporary, path).map_err(failed)
    }
}

pub(super) struct Options {
    pub adopt_journal_manager: bool,
    pub first_channel_only: bool,
    pub keep_private: bool,
    /// The team channel's name; the team's name by default.
    pub channel: Option<String>,
    pub model: Option<String>,
    pub journal_dir: PathBuf,
    /// Seat a one-agent add in this existing channel instead of a team
    /// channel: no channel is created and the agent gets no team section.
    pub existing_channel: Option<Uuid>,
}

/// Read completed deployments from the same journals the importer resumes.
pub(super) fn list_deployed(
    directory: &Path,
    relay: &str,
    owner: &str,
    manager: &str,
) -> Result<Vec<Value>, CliError> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(CliError::Other(format!(
                "could not read team journals: {error}"
            )))
        }
    };
    let sample = Journal::path(directory, "", relay, owner);
    let suffix = sample
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| CliError::Other("invalid team journal filename".into()))?;
    let mut agents = Vec::new();
    let mut seen = BTreeSet::new();
    for (index, entry) in entries.enumerate() {
        if index >= 2_000 {
            return Err(CliError::Other("too many local team journal files".into()));
        }
        let entry = entry
            .map_err(|error| CliError::Other(format!("could not list team journals: {error}")))?;
        if !entry.file_name().to_string_lossy().ends_with(suffix)
            || !entry
                .file_type()
                .map_err(|error| {
                    CliError::Other(format!("could not inspect team journal: {error}"))
                })?
                .is_file()
        {
            continue;
        }
        let Some(journal) = Journal::load(&entry.path())? else {
            continue;
        };
        if journal.relay != relay
            || journal.owner != owner
            || journal.manager.as_deref() != Some(manager)
        {
            continue;
        }
        for member in journal.members.iter().filter(|member| member.deployed) {
            if seen.insert(member.pubkey.clone()) {
                agents.push(DeployedAgent {
                    name: member.name.clone(),
                    pubkey: member.pubkey.clone(),
                });
            }
        }
    }
    agents.sort_by(|a, b| a.name.cmp(&b.name).then(a.pubkey.cmp(&b.pubkey)));
    agents
        .into_iter()
        .map(|agent| {
            serde_json::to_value(agent).map_err(|error| {
                CliError::Other(format!("could not encode deployed agent: {error}"))
            })
        })
        .collect()
}

/// Import `team` for the owner `client` signs as, and return the report.
/// Agents whose deploy failed are listed under `failed`; see [`outcome`].
pub(super) async fn import(
    client: &BuzzClient,
    manager: &Manager,
    team: &Team,
    options: Options,
) -> Result<Value, CliError> {
    let owner = client.keys().clone();
    let owner_hex = owner.public_key().to_hex();
    let path = Journal::path(
        &options.journal_dir,
        &team.name,
        client.relay_url(),
        &owner_hex,
    );
    let _lock = JournalLock::acquire(&path)?;
    let mut journal = Journal::load(&path)?.unwrap_or_else(|| Journal {
        team: team.name.clone(),
        relay: client.relay_url().to_owned(),
        owner: owner_hex.clone(),
        manager: Some(manager.manager.to_hex()),
        ..Journal::default()
    });
    if journal.owner != owner_hex
        || journal.relay != client.relay_url()
        || journal.team != team.name
    {
        return Err(CliError::Other(format!(
            "{} belongs to another owner, relay, or team",
            path.display()
        )));
    }
    let manager_hex = manager.manager.to_hex();
    if journal.manager.is_none() && options.adopt_journal_manager {
        journal.manager = Some(manager_hex.clone());
        journal.save(&path)?;
    }
    if journal.manager.as_deref() != Some(&manager_hex) {
        return Err(CliError::Usage("team journal belongs to another or unrecorded manager; reconcile older deployments with the operator before using --adopt-journal-manager".into()));
    }
    // A one-agent add's journal holds that agent only: a retry with another
    // name must not mint a second identity under the same add ID.
    if options.existing_channel.is_some()
        && journal
            .members
            .iter()
            .any(|entry| !team.members.iter().any(|member| member.name == entry.name))
    {
        return Err(CliError::Usage(
            "agent_add_differs: this add already created an agent with another name".into(),
        )
        .before_agent_write(AddRefusal::AgentAddDiffers));
    }

    let needs_channels = !options.first_channel_only
        && team.members.iter().any(|member| {
            !journal
                .members
                .iter()
                .any(|entry| entry.name == member.name)
        });
    let channels = if needs_channels {
        let targets = worker_channels::discover(client).await?;
        let first = options.existing_channel.or(journal.channel_id);
        let count = targets.len() + usize::from(!first.is_some_and(|id| targets.contains_key(&id)));
        if count > super::channel_agents::LAUNCHER_CHANNELS {
            let error = CliError::Usage("agent_channel_limit: mentions support up to 64 channels per worker; choose only the first channel, then add individual memberships".into());
            return Err(if options.existing_channel.is_some() {
                error.before_agent_write(AddRefusal::AgentChannelLimit)
            } else {
                error
            });
        }
        targets
    } else {
        BTreeMap::new()
    };

    // 1. Identities, saved before anything is published.
    for member in &team.members {
        if journal
            .members
            .iter()
            .any(|entry| entry.name == member.name)
        {
            continue;
        }
        let keys = Keys::generate();
        let auth_tag = buzz_sdk::nip_oa::compute_auth_tag(&owner, &keys.public_key(), "")
            .map_err(|error| CliError::Other(format!("could not attest the agent: {error}")))?;
        journal.members.push(Entry {
            name: member.name.clone(),
            pubkey: keys.public_key().to_hex(),
            nsec: keys
                .secret_key()
                .to_bech32()
                .map_err(|_| CliError::Other("could not encode the agent key".into()))?,
            auth_tag,
            profile: false,
            listed: false,
            joined: false,
            pending_channels: channels
                .keys()
                .copied()
                .filter(|id| {
                    Some(*id) != options.existing_channel && Some(*id) != journal.channel_id
                })
                .collect(),
            initial_sharing: (!options.keep_private).then_some(InitialSharing::Pending),
            pending_shares: BTreeSet::new(),
            deployed: false,
            runtime: None,
            pending_launch: None,
            welcome: None,
            request_id: None,
            settings: agent_settings::State::default(),
        });
        journal.save(&path)?;
    }
    let identities: Vec<(Member, Keys)> = team
        .members
        .iter()
        .map(|member| {
            let entry = entry(&journal, &member.name)?;
            let keys = Keys::parse(&entry.nsec)
                .map_err(|_| CliError::Other(format!("{} holds an invalid key", path.display())))?;
            let mut member = member.clone();
            if let Some(runtime) = &entry.runtime {
                member.runtime.clone_from(runtime);
            }
            Ok((member, keys))
        })
        .collect::<Result<_, CliError>>()?;
    let roster: Vec<(String, PublicKey)> = identities
        .iter()
        .map(|(member, keys)| (member.name.clone(), keys.public_key()))
        .collect();

    // 2. Profiles and listings.
    for (member, keys) in &identities {
        let auth = entry(&journal, &member.name)?.auth_tag.clone();
        let phase = entry(&journal, &member.name)?.deploy_phase(&path)?;
        if !phase.is_profile_published() {
            publish_profile(client, member, keys, &auth).await?;
            entry_mut(&mut journal, &member.name)?.mark_profile_published();
            journal.save(&path)?;
        }
        let phase = entry(&journal, &member.name)?.deploy_phase(&path)?;
        if !phase.is_listed() {
            let content = serde_json::to_string(&AgentListingContent {
                parallelism: 1,
                respond_to: "owner-only",
                name: &member.name,
            })
            .map_err(|error| CliError::Other(format!("could not encode agent listing: {error}")))?;
            let builder = EventBuilder::new(Kind::Custom(LISTING_KIND), content).tags([
                tag(&["d", &keys.public_key().to_hex()])?,
                tag(&["runtime", REMOTE_RUNTIME])?,
            ]);
            submit(client, client.sign_event(builder)?, "agent listing").await?;
            entry_mut(&mut journal, &member.name)?.mark_listed();
            journal.save(&path)?;
        }
    }

    // 3. The team channel, or the existing channel of a one-agent add.
    let channel = match (journal.channel_id, options.existing_channel) {
        (Some(saved), Some(wanted)) if saved != wanted => {
            return Err(CliError::Usage(
                "agent_add_differs: this add already uses another channel".into(),
            ))
        }
        (Some(channel), _) => channel,
        (None, wanted) => {
            let channel = wanted.unwrap_or_else(Uuid::new_v4);
            journal.channel_id = Some(channel);
            journal.save(&path)?;
            channel
        }
    };
    if options.existing_channel.is_none() && !journal.channel_created {
        // A lost reply may have created it already: create only when absent.
        if !channel_exists(client, channel).await? {
            let name = options.channel.clone().unwrap_or_else(|| team.name.clone());
            create_channel(client, channel, &name, &team.name).await?;
        }
        journal.channel_created = true;
        journal.save(&path)?;
    }
    for (member, keys) in &identities {
        if !entry(&journal, &member.name)?
            .deploy_phase(&path)?
            .is_joined()
        {
            join_worker(client, channel, &keys.public_key()).await?;
            entry_mut(&mut journal, &member.name)?.mark_joined();
            journal.save(&path)?;
        }
        if entry(&journal, &member.name)?.initial_sharing == Some(InitialSharing::Pending) {
            let shared = share_joined_worker(client, channel, keys.public_key()).await?;
            entry_mut(&mut journal, &member.name)?.initial_sharing = Some(if shared {
                InitialSharing::Shared
            } else {
                InitialSharing::Private
            });
            journal.save(&path)?;
        }
    }

    // 4. One deploy per agent, bound to its welcome thread.
    let solo = options.existing_channel.is_some();
    let (mut failed, mut warnings): (Vec<ImportFailure>, Vec<ImportWarning>) =
        (Vec::new(), Vec::new());
    for (member, keys) in &identities {
        let pending = match entry(&journal, &member.name)?.deploy_phase(&path)? {
            MemberDeployPhase::Deployed => continue,
            MemberDeployPhase::Deploying(pending) => *pending,
            MemberDeployPhase::JoinedChannel => {
                let welcome = welcome(client, member, keys, channel, solo)?;
                let request_id = Uuid::new_v4().to_string();
                let entry = entry_mut(&mut journal, &member.name)?;
                entry.record_deploy_intent(&welcome, request_id.clone())?;
                journal.save(&path)?;
                PendingDeploy {
                    welcome,
                    request_id,
                    pending_launch: None,
                }
            }
            _ => {
                return Err(CliError::Other(format!(
                    "the journal lost {}'s welcome",
                    member.name
                )));
            }
        };
        let auth = entry(&journal, &member.name)?.auth_tag.clone();
        let harness = harness(&member.runtime);
        let launch = match pending.pending_launch {
            Some(launch) => launch,
            None => {
                let prompt = if solo {
                    String::new()
                } else {
                    team_prompt(team, &roster, &keys.public_key())
                };
                launch(
                    member,
                    harness,
                    options.model.as_deref().or(member.model.as_deref()),
                    &prompt,
                    &owner.public_key(),
                )
            }
        };
        let target = Deploy {
            member,
            keys,
            auth_tag: &auth,
            channel,
            welcome: pending.welcome,
            request_id: &pending.request_id,
        };
        let payload = deploy_payload(client, manager, &target, launch.clone())?;
        let request =
            buzz_session_control::Request::new(Op::Deploy, pending.request_id.clone(), payload);
        if buzz_session_control::build_request(
            keys,
            &manager.manager,
            Some(&auth),
            &request,
            nostr::Timestamp::now(),
        )
        .is_err()
        {
            let entry = entry_mut(&mut journal, &member.name)?;
            // This envelope cannot have reached the manager. Permit corrected input.
            entry.pending_launch = None;
            entry.runtime = None;
            journal.save(&path)?;
            failed.push(ImportFailure {
                name: member.name.clone(),
                error: "deploy request failed local validation; shorten instructions or team content and retry".into(),
            });
            continue;
        }
        if entry(&journal, &member.name)?.pending_launch.is_none() {
            let entry = entry_mut(&mut journal, &member.name)?;
            entry.runtime = Some(member.runtime.clone());
            entry.pending_launch = Some(launch.clone());
            journal.save(&path)?;
        }
        match deploy(client, manager, target, launch.clone()).await {
            Ok(paseo_sync) => {
                agent_settings::record_launch(&path, &mut journal, &member.name, launch)?;
                let entry = entry_mut(&mut journal, &member.name)?;
                entry.mark_deployed();
                journal.save(&path)?;
                // The agent runs; only the daemon's agent list is stale.
                if let Some(error) = paseo_sync {
                    warnings.push(ImportWarning {
                        name: member.name.clone(),
                        paseo_sync: error,
                    });
                }
            }
            Err(error) => {
                // A definite refusal started nothing: a retry needs a new
                // request ID, or the manager replays this refusal. An
                // uncertain result keeps the ID so a retry is deduplicated.
                if error.to_string().starts_with(super::REFUSED) {
                    let entry = entry_mut(&mut journal, &member.name)?;
                    entry.request_id = Some(Uuid::new_v4().to_string());
                    entry.runtime = None;
                    entry.pending_launch = None;
                    journal.save(&path)?;
                }
                failed.push(ImportFailure {
                    name: member.name.clone(),
                    error: error.to_string(),
                });
            }
        }
    }
    // A first start can take minutes. Check current membership before issuing invitations.
    let channels = if journal
        .members
        .iter()
        .any(|entry| entry.deployed && !entry.pending_channels.is_empty())
    {
        worker_channels::discover(client).await
    } else {
        Ok(BTreeMap::new())
    };
    let mut channel_failures: BTreeMap<Uuid, PendingChannelFailure> = BTreeMap::new();
    for (member, keys) in &identities {
        let saved = entry(&journal, &member.name)?;
        if !saved.deploy_phase(&path)?.is_deployed() {
            continue;
        }
        let share_on_join = saved.initial_sharing.is_some();
        for id in saved.pending_channels.clone() {
            let targets = match &channels {
                Ok(targets) => targets,
                Err(error) => {
                    channel_failures
                        .entry(id)
                        .or_insert_with(|| PendingChannelFailure {
                            channel_id: id,
                            name: String::new(),
                            error: error.to_string(),
                        });
                    continue;
                }
            };
            if let Some(target) = targets.get(&id) {
                if let Err(error) = target.join(client, &keys.public_key()).await {
                    channel_failures
                        .entry(id)
                        .or_insert_with(|| PendingChannelFailure {
                            channel_id: id,
                            name: target.name.clone(),
                            error: error.to_string(),
                        });
                    continue;
                }
                if share_on_join {
                    entry_mut(&mut journal, &member.name)?
                        .pending_shares
                        .insert(id);
                }
            }
            // A successful join or a channel that left the owner's eligible scope.
            entry_mut(&mut journal, &member.name)?
                .pending_channels
                .remove(&id);
            journal.save(&path)?;
        }
        for id in entry(&journal, &member.name)?.pending_shares.clone() {
            if let Err(error) = share_joined_worker(client, id, keys.public_key()).await {
                channel_failures.entry(id).or_insert_with(|| {
                    let name = channels
                        .as_ref()
                        .ok()
                        .and_then(|targets| targets.get(&id))
                        .map(|target| target.name.clone())
                        .unwrap_or_default();
                    PendingChannelFailure {
                        channel_id: id,
                        name,
                        error: error.to_string(),
                    }
                });
                continue;
            }
            entry_mut(&mut journal, &member.name)?
                .pending_shares
                .remove(&id);
            journal.save(&path)?;
        }
    }
    let agents: Vec<ImportAgentReport> = identities
        .iter()
        .map(|(member, keys)| {
            let saved = entry(&journal, &member.name)?;
            let deployed = saved.deployed;
            let runtime = agent_settings::confirmed_runtime(&path, &journal, &member.name)?;
            Ok(ImportAgentReport {
                name: member.name.clone(),
                pubkey: keys.public_key().to_hex(),
                harness: runtime
                    .or_else(|| {
                        journal
                            .members
                            .iter()
                            .find(|entry| entry.name == member.name)
                            .and_then(|entry| entry.runtime.as_deref())
                            .map(|runtime| harness(runtime).id.to_owned())
                    })
                    .unwrap_or_else(|| {
                        if deployed {
                            "unknown".into()
                        } else {
                            harness(&member.runtime).id.into()
                        }
                    }),
                deployed,
                shared: saved.initial_sharing == Some(InitialSharing::Shared),
            })
        })
        .collect::<Result<Vec<_>, CliError>>()?;
    let pending_channel_count = channel_failures.len();
    let report = ImportReport {
        team: team.name.clone(),
        channel_id: channel,
        agents,
        failed,
        pending_channel_count,
        pending_channels: channel_failures.into_values().take(8).collect(),
        warnings,
        journal: path.display().to_string(),
    };
    serde_json::to_value(report)
        .map_err(|error| CliError::Other(format!("could not encode import report: {error}")))
}

/// A sharing retry never restores a membership removed since the invitation.
async fn share_joined_worker(
    client: &BuzzClient,
    channel: Uuid,
    worker: PublicKey,
) -> Result<bool, CliError> {
    use super::channel_agents::{self, Presence};

    let relay = channel_agents::relay_key(client).await?;
    let rows = channel_agents::strong(
        client,
        json!({"kinds": [39002], "authors": [relay], "#d": [channel]}),
    )
    .await?;
    let rosters =
        channel_agents::index_rosters(channel_agents::events(rows, "channel roster")?, relay)?;
    let roster = rosters.get(&channel).and_then(Option::as_ref);
    match channel_agents::presence(roster, &worker) {
        Presence::Posting => channel_agents::share_new_worker(client, channel, worker).await,
        Presence::Absent | Presence::NonPosting => Ok(false),
        Presence::Unknown => Err(CliError::Other(
            "worker membership could not be read before sharing; retry".into(),
        )),
    }
}

/// Fail after reporting when any agent did not deploy, so a rerun is
/// visibly needed.
pub(super) fn outcome(report: &Value) -> Result<(), CliError> {
    let view: ImportOutcomeView =
        serde_json::from_value(report.clone()).unwrap_or(ImportOutcomeView {
            failed: Vec::new(),
            pending_channel_count: 0,
        });
    if view.pending_channel_count > 0 {
        return Err(CliError::Other("some channel memberships or sharing grants are pending; check pending_channels and retry the same import".into()));
    }
    if view.failed.is_empty() {
        return Ok(());
    }
    Err(CliError::Other(format!(
        "{} agent(s) did not deploy; rerun `buzz paseo import-team` to retry them",
        view.failed.len()
    )))
}

/// Omit the role so the relay preserves an existing role under its membership lock.
async fn join_worker(
    client: &BuzzClient,
    channel: Uuid,
    worker: &PublicKey,
) -> Result<(), CliError> {
    let builder = buzz_sdk::build_add_member(channel, &worker.to_hex(), None)
        .map_err(|error| CliError::Other(format!("build_add_member failed: {error}")))?;
    let builder = crate::commands::unique_write(builder)?;
    submit_once(client, client.sign_event(builder)?, "channel membership").await
}

fn entry<'a>(journal: &'a Journal, name: &str) -> Result<&'a Entry, CliError> {
    journal
        .members
        .iter()
        .find(|entry| entry.name == name)
        .ok_or_else(|| CliError::Other(format!("the journal has no entry for {name}")))
}

fn entry_mut<'a>(journal: &'a mut Journal, name: &str) -> Result<&'a mut Entry, CliError> {
    journal
        .members
        .iter_mut()
        .find(|entry| entry.name == name)
        .ok_or_else(|| CliError::Other(format!("the journal has no entry for {name}")))
}

fn tag(parts: &[&str]) -> Result<Tag, CliError> {
    Tag::parse(parts.iter().copied())
        .map_err(|error| CliError::Other(format!("invalid tag: {error}")))
}

/// Submit an event that may already be stored: a duplicate is success.
async fn submit_once(client: &BuzzClient, event: nostr::Event, what: &str) -> Result<(), CliError> {
    match submit(client, event, what).await {
        Err(CliError::Conflict(_)) => Ok(()),
        result => result,
    }
}

async fn channel_exists(client: &BuzzClient, channel: Uuid) -> Result<bool, CliError> {
    let response = client
        .query(&json!({"kinds": [39000], "#d": [channel.to_string()], "limit": 1}))
        .await?;
    let events: Vec<Value> = serde_json::from_str(&response)
        .map_err(|_| CliError::Other("invalid channel metadata response".into()))?;
    Ok(!events.is_empty())
}

async fn submit(client: &BuzzClient, event: nostr::Event, what: &str) -> Result<(), CliError> {
    let response = client.submit_event(event).await?;
    super::super::parse_write_response(&response, &format!("{what} changed concurrently; rerun"))
        .map(|_| ())
}

/// The agent's kind 0, signed by the agent and admitted through its
/// attestation, with its avatar uploaded first.
async fn publish_profile(
    client: &BuzzClient,
    member: &Member,
    keys: &Keys,
    auth_tag: &str,
) -> Result<(), CliError> {
    let tag = buzz_sdk::nip_oa::parse_auth_tag(auth_tag)
        .map_err(|_| CliError::Other("invalid agent attestation".into()))?;
    let agent = BuzzClient::new(
        client.relay_url().to_owned(),
        keys.clone(),
        Some(tag),
        Some(auth_tag.to_owned()),
    )?;
    let picture = match &member.avatar {
        Some(avatar) => Some(agent.upload_bytes(avatar.clone()).await?.url),
        None => None,
    };
    let content = serde_json::to_string(&AgentProfileContent {
        name: &member.name,
        display_name: &member.name,
        bot: true,
        about: member.about.as_deref(),
        picture,
    })
    .map_err(|error| CliError::Other(format!("could not encode agent profile: {error}")))?;
    let event = agent.sign_event(EventBuilder::new(Kind::Metadata, content))?;
    submit(&agent, event, "agent profile").await
}

async fn create_channel(
    client: &BuzzClient,
    id: Uuid,
    name: &str,
    team: &str,
) -> Result<(), CliError> {
    let about = format!("The {team} agent team.");
    let builder = buzz_sdk::build_create_channel(
        id,
        name,
        Some(buzz_sdk::Visibility::Private),
        Some(buzz_sdk::ChannelKind::Stream),
        Some(&about),
        None,
        false,
    )
    .map_err(|error| CliError::Other(format!("build_create_channel failed: {error}")))?;
    submit(client, client.sign_event(builder)?, "team channel").await
}

/// The owner's signed welcome mention that a member's first deploy answers.
fn welcome(
    client: &BuzzClient,
    member: &Member,
    keys: &Keys,
    channel: Uuid,
    solo: bool,
) -> Result<nostr::Event, CliError> {
    let agent = keys.public_key().to_hex();
    let greeting = if solo {
        "welcome"
    } else {
        "welcome to the team"
    };
    let content = format!(
        "@{} {greeting}. Reply with a one-line hello so I know you are running.",
        member.name
    );
    let builder =
        buzz_sdk::build_message(channel, &content, None, &[agent.as_str()], false, &[], &[])
            .map_err(|error| CliError::Other(format!("build_message failed: {error}")))?;
    client.sign_event(builder)
}

/// One member's deploy, bound to its saved welcome and request ID.
struct Deploy<'a> {
    member: &'a Member,
    keys: &'a Keys,
    auth_tag: &'a str,
    channel: Uuid,
    welcome: nostr::Event,
    request_id: &'a str,
}

/// Post the saved welcome (a repeat is a duplicate), then deploy the agent
/// into its thread, signed as the agent. The replay floor lets the new
/// Sandbox read the welcome it answers. Returns the manager's `paseo_sync`
/// warning, if any.
fn deploy_payload(
    client: &BuzzClient,
    manager: &Manager,
    target: &Deploy<'_>,
    mut launch: Value,
) -> Result<Value, CliError> {
    let Deploy {
        member,
        keys,
        auth_tag,
        channel,
        welcome,
        request_id,
    } = target;
    let agent = keys.public_key().to_hex();
    let (root, floor) = (welcome.id.to_hex(), welcome.created_at.as_secs());
    launch["policy_env"]["BUZZ_ACP_REPLAY_FLOOR"] = json!(floor.to_string());
    let nsec = keys
        .secret_key()
        .to_bech32()
        .map_err(|_| CliError::Other("could not encode the agent key".into()))?;
    Ok(json!({
        "op": "deploy",
        "request_id": request_id,
        "agent": {
            "name": member.name,
            "relay_url": manager.relay(),
            "private_key_nsec": nsec,
            "auth_tag": auth_tag,
            "env_vars": {},
            "launch": launch,
        },
        "provider_config": {
            "sandbox": {"channel_id": channel.to_string(), "thread_root": root},
            "identity_policy": {"agent_pubkey": agent, "owner_pubkey": client.keys().public_key().to_hex()},
        },
    }))
}

async fn deploy(
    client: &BuzzClient,
    manager: &Manager,
    target: Deploy<'_>,
    launch: Value,
) -> Result<Option<Value>, CliError> {
    let payload = deploy_payload(client, manager, &target, launch)?;
    let Deploy {
        keys,
        auth_tag,
        welcome,
        request_id,
        ..
    } = target;
    submit_once(client, welcome, "welcome message").await?;
    let response = manager
        .call_as(
            keys,
            auth_tag,
            Op::Deploy,
            request_id,
            payload,
            DEPLOY_BUDGET,
        )
        .await?;
    Ok(response.get("paseo_sync").cloned())
}

#[cfg(test)]
#[path = "team_tests.rs"]
pub(super) mod tests;

#[cfg(test)]
mod phase_tests {
    use super::*;

    #[test]
    fn member_deploy_phase_progresses_cleanly_through_journal_lifecycle() {
        let path = Path::new("/tmp/journal.json");
        let keys = Keys::generate();
        let mut entry = Entry {
            name: "Frigg".into(),
            pubkey: keys.public_key().to_hex(),
            nsec: keys.secret_key().to_bech32().unwrap(),
            auth_tag: String::new(),
            profile: false,
            listed: false,
            joined: false,
            pending_channels: BTreeSet::new(),
            pending_shares: BTreeSet::new(),
            initial_sharing: None,
            deployed: false,
            runtime: None,
            pending_launch: None,
            welcome: None,
            request_id: None,
            settings: agent_settings::State::default(),
        };
        assert_eq!(
            entry.deploy_phase(path).unwrap(),
            MemberDeployPhase::Unpublished
        );
        entry.mark_profile_published();
        assert_eq!(
            entry.deploy_phase(path).unwrap(),
            MemberDeployPhase::ProfilePublished
        );
        entry.mark_listed();
        assert_eq!(entry.deploy_phase(path).unwrap(), MemberDeployPhase::Listed);
        entry.mark_joined();
        assert_eq!(
            entry.deploy_phase(path).unwrap(),
            MemberDeployPhase::JoinedChannel
        );
        let event = EventBuilder::new(Kind::Custom(9), "hello")
            .sign_with_keys(&keys)
            .unwrap();
        entry.record_deploy_intent(&event, "req-1".into()).unwrap();
        assert!(matches!(
            entry.deploy_phase(path).unwrap(),
            MemberDeployPhase::Deploying(ref pending) if pending.request_id == "req-1"
        ));
        entry.mark_deployed();
        assert_eq!(
            entry.deploy_phase(path).unwrap(),
            MemberDeployPhase::Deployed
        );
    }

    #[test]
    fn incomplete_deploy_intent_fails_closed_without_modifying_entry() {
        let path = Path::new("/tmp/journal.json");
        let keys = Keys::generate();
        let event = EventBuilder::new(Kind::Custom(9), "hello")
            .sign_with_keys(&keys)
            .unwrap();
        let welcome_val = serde_json::to_value(&event).unwrap();
        let base = Entry {
            name: "Frigg".into(),
            pubkey: keys.public_key().to_hex(),
            nsec: keys.secret_key().to_bech32().unwrap(),
            auth_tag: String::new(),
            profile: true,
            listed: true,
            joined: true,
            pending_channels: BTreeSet::new(),
            pending_shares: BTreeSet::new(),
            initial_sharing: None,
            deployed: false,
            runtime: None,
            pending_launch: None,
            welcome: None,
            request_id: None,
            settings: agent_settings::State::default(),
        };

        // Saved welcome without request_id must fail closed (not fall back to JoinedChannel).
        let mut welcome_only = base.clone();
        welcome_only.welcome = Some(welcome_val.clone());
        let snapshot = welcome_only.clone();
        assert!(welcome_only.deploy_phase(path).is_err());
        assert_eq!(welcome_only, snapshot);

        // Saved request_id without welcome must also fail closed.
        let mut request_only = base.clone();
        request_only.request_id = Some("req-1".into());
        assert!(request_only.deploy_phase(path).is_err());

        // Saved pending_launch without welcome/request_id must also fail closed.
        let mut launch_only = base;
        launch_only.pending_launch = Some(json!({"model": "test"}));
        assert!(launch_only.deploy_phase(path).is_err());
    }
}
