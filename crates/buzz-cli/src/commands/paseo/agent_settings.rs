//! Locally saved agent settings, applied through the existing agent-signed Deploy.
use super::*;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    pub runtime: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: bool,
    pub instructions: String,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
}

impl Settings {
    fn validate(&self) -> Result<(), CliError> {
        let invalid = || {
            CliError::Usage("invalid agent settings; use the supported harness, effort and environment controls".into())
        };
        if !["codex", "claude", "gemini", "buzz-agent"].contains(&self.runtime.as_str())
            || self.model.as_ref().is_some_and(|value| {
                value.is_empty()
                    || value != value.trim()
                    || value.len() > 256
                    || value.chars().any(char::is_control)
            })
            || self.instructions.len() > 16_384
            || self.instructions.contains('\0')
            || self.environment.len() > 16
        {
            return Err(invalid());
        }
        if self.effort.as_ref().is_some_and(|value| {
            !["low", "medium", "high", "xhigh", "max"].contains(&value.as_str())
        }) || self.runtime == "buzz-agent"
            && self
                .model
                .as_ref()
                .is_none_or(|model| model.trim().is_empty())
        {
            return Err(invalid());
        }
        if self.environment.iter().any(|(key, value)| {
            !environment_key(key)
                || credential_value(value)
                || value.len() > 256
                || value.chars().any(char::is_control)
        }) {
            return Err(invalid());
        }
        Ok(())
    }

    fn launch(&self, member: &Entry, owner: &PublicKey, previous: Option<&Value>) -> Value {
        let persona = Member {
            name: member.name.clone(),
            runtime: self.runtime.clone(),
            instructions: self.instructions.clone(),
            model: None,
            effort: None,
            about: None,
            avatar: None,
        };
        let team = previous
            .and_then(|value| value.pointer("/policy_env/BUZZ_ACP_TEAM_INSTRUCTIONS"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut value = launch(
            &persona,
            harness(&self.runtime),
            self.model.as_deref(),
            team,
            owner,
        );
        // Preserve compatible policy values this editor does not own.
        if let Some(previous) = previous.and_then(|value| value["policy_env"].as_object()) {
            for (key, old) in previous {
                if ![
                    "BUZZ_ACP_MODEL",
                    "ANTHROPIC_MODEL",
                    "EDITOR",
                    "VISUAL",
                    "PAGER",
                    "SHELL",
                    "BROWSER",
                    "GIT_SSH",
                    "GIT_EXTERNAL_DIFF",
                    "BUZZ_AGENT_MODEL",
                    "BUZZ_ACP_EFFORT_LEVEL",
                    "BUZZ_ACP_FAST_MODE",
                    "BUZZ_ACP_SYSTEM_PROMPT",
                    "MCP_HOOK_SERVERS",
                    "BUZZ_ACP_REPLAY_FLOOR",
                ]
                .contains(&key.as_str())
                    && value["policy_env"].get(key).is_none()
                {
                    value["policy_env"][key] = old.clone();
                }
            }
        }
        value["env"] = json!(self.environment);
        if let Some(effort) = &self.effort {
            value["policy_env"]["BUZZ_ACP_EFFORT_LEVEL"] = json!(effort);
        }
        if self.fast {
            value["policy_env"]["BUZZ_ACP_FAST_MODE"] = json!("on");
        }
        value
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub(super) struct State {
    pub desired: Option<Settings>,
    pub applied: Option<Settings>,
    pub last_launch: Option<Value>,
    pub pending: Option<Pending>,
    #[serde(default)]
    pub retry: Option<Pending>,
    #[serde(default)]
    pub applied_revision: Option<u64>,
    #[serde(default)]
    pub revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct Pending {
    settings: Settings,
    launch: Value,
    welcome: Value,
    request_id: String,
    #[serde(default)]
    refused: bool,
}

#[derive(Serialize, Deserialize)]
struct Record {
    owner: String,
    relay: String,
    manager: String,
    agent: String,
    state: State,
}

pub(super) fn state_path(path: &Path, journal: &Journal, agent: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let scope = json!([journal.owner, journal.relay, journal.manager, agent]).to_string();
    path.parent()
        .unwrap_or(Path::new("."))
        .join(".agent-settings")
        .join(format!(
            "{}.json",
            hex::encode(Sha256::digest(scope.as_bytes()))
        ))
}

fn load_state(path: &Path, journal: &Journal, index: usize) -> Result<State, CliError> {
    use std::io::Read;
    let member = &journal.members[index];
    let path = state_path(path, journal, &member.pubkey);
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
        Err(_) => {
            return Err(CliError::Other(
                "could not read retained agent settings".into(),
            ))
        }
    };
    let mut bytes = Vec::new();
    file.take(1_048_577)
        .read_to_end(&mut bytes)
        .map_err(|_| CliError::Other("could not read retained agent settings".into()))?;
    if bytes.len() > 1_048_576 {
        return Err(CliError::Other(
            "retained agent settings exceed the size limit".into(),
        ));
    }
    let record: Record = serde_json::from_slice(&bytes).map_err(|_| {
        CliError::Other("retained agent settings are corrupt; preserve the private backup".into())
    })?;
    if record.owner != journal.owner
        || record.relay != journal.relay
        || Some(record.manager.as_str()) != journal.manager.as_deref()
        || record.agent != member.pubkey
    {
        return Err(recovery());
    }
    Ok(record.state)
}

fn save_state(path: &Path, journal: &Journal, index: usize) -> Result<(), CliError> {
    use std::io::Write;
    let member = &journal.members[index];
    let path = state_path(path, journal, &member.pubkey);
    let directory = path.parent().ok_or_else(recovery)?;
    std::fs::create_dir_all(directory)
        .map_err(|_| CliError::Other("could not create agent settings directory".into()))?;
    let record = Record {
        owner: journal.owner.clone(),
        relay: journal.relay.clone(),
        manager: journal.manager.clone().ok_or_else(recovery)?,
        agent: member.pubkey.clone(),
        state: member.settings.clone(),
    };
    let bytes = serde_json::to_vec(&record)
        .map_err(|_| CliError::Other("could not encode retained agent settings".into()))?;
    if bytes.len() > 1_048_576 {
        return Err(CliError::Usage(
            "retained agent settings exceed the size limit".into(),
        ));
    }
    let temporary = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(&temporary)
        .map_err(|_| CliError::Other("could not persist retained agent settings".into()))?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|_| CliError::Other("could not persist retained agent settings".into()))?;
    std::fs::rename(temporary, &path)
        .map_err(|_| CliError::Other("could not commit retained agent settings".into()))?;
    std::fs::File::open(directory)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| CliError::Other("could not sync retained agent settings".into()))
}

pub(super) fn record_launch(
    path: &Path,
    journal: &mut Journal,
    name: &str,
    launch: Value,
) -> Result<(), CliError> {
    let index = journal
        .members
        .iter()
        .position(|member| member.name == name)
        .ok_or_else(recovery)?;
    let mut state = load_state(path, journal, index)?;
    if state.last_launch.is_none() {
        state.last_launch = Some(launch);
        state.applied_revision = Some(0);
    }
    journal.members[index].settings = state;
    save_state(path, journal, index)
}

pub(super) fn confirmed_runtime(
    path: &Path,
    journal: &Journal,
    name: &str,
) -> Result<Option<String>, CliError> {
    let index = journal
        .members
        .iter()
        .position(|member| member.name == name)
        .ok_or_else(recovery)?;
    let state = load_state(path, journal, index)?;
    Ok(state
        .last_launch
        .as_ref()
        .and_then(|launch| launch["command"].as_str())
        .and_then(|command| match command {
            "codex-acp" => Some("codex"),
            "claude-agent-acp" => Some("claude"),
            "agy" => Some("gemini"),
            "buzz-agent" => Some("buzz-agent"),
            _ => None,
        })
        .map(str::to_owned))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Save {
    revision: u64,
    replace_unknown: bool,
    settings: Settings,
}

fn environment_key(key: &str) -> bool {
    let mut chars = key.chars();
    if key.len() > 128
        || !chars
            .next()
            .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        || !chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
    {
        return false;
    }
    let key = key.to_ascii_uppercase();
    !["BUZZ_", "NOSTR_", "LD_", "DYLD_"]
        .iter()
        .any(|prefix| key.starts_with(prefix))
        && ![
            &["TOKEN"][..],
            &["PASSWORD"][..],
            &["SECRET"][..],
            &["PRIVATE", "KEY"][..],
            &["AUTH", "TAG"][..],
            &["API", "KEY"][..],
        ]
        .iter()
        .any(|wanted| {
            key.split('_')
                .collect::<Vec<_>>()
                .windows(wanted.len())
                .any(|parts| parts == *wanted)
        })
        && ![
            "PATH",
            "HOME",
            "CODEX_HOME",
            "ENV",
            "BASH_ENV",
            "NODE_OPTIONS",
            "PYTHONPATH",
            "ANTHROPIC_MODEL",
            "EDITOR",
            "VISUAL",
            "PAGER",
            "SHELL",
            "BROWSER",
            "GIT_SSH",
            "GIT_EXTERNAL_DIFF",
        ]
        .contains(&key.as_str())
        && !["_COMMAND", "_CMD", "_EDITOR", "PAGER", "_ASKPASS"]
            .iter()
            .any(|suffix| key.ends_with(suffix))
}

fn credential_value(value: &str) -> bool {
    static PATTERNS: std::sync::OnceLock<Result<Vec<regex::Regex>, regex::Error>> =
        std::sync::OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| [
        r"(?i)[a-z][a-z0-9+.-]*://[^\s/@:]*:[^\s/@]+@",
        r"-----BEGIN [A-Z ]*PRIVATE KEY-----",
        r"(?-u:\b)eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.",
        r"(?-u:\b)(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{20,}|xox[abposr]-[A-Za-z0-9_-]{10,}|sk-(?:ant-|proj-)?[A-Za-z0-9_-]{20,}|sk_(?:live|test)_[A-Za-z0-9_]{16,}|(?:AKIA|ASIA)[0-9A-Z]{16}|ops_[A-Za-z0-9_-]{20,}|nsec1[02-9ac-hj-np-z]{50,})",
    ].iter().map(|pattern| regex::Regex::new(pattern)).collect());
    static PARAMETERS: std::sync::OnceLock<Result<regex::Regex, regex::Error>> =
        std::sync::OnceLock::new();
    let parameters =
        PARAMETERS.get_or_init(|| regex::Regex::new(r"(?:^|[?&;\s])([^=\s?&;]+)\s*=\s*([^\s&;]*)"));
    let Ok(parameters) = parameters else {
        return true;
    };
    for captures in parameters.captures_iter(value) {
        let (Some(name), Some(parameter)) = (captures.get(1), captures.get(2)) else {
            return true;
        };
        let name = decode_parameter_name(name.as_str());
        if ["password", "passwd", "pwd"]
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
            && !parameter.as_str().is_empty()
        {
            return true;
        }
    }
    match patterns {
        Ok(patterns) => patterns.iter().any(|pattern| pattern.is_match(value)),
        Err(_) => true,
    }
}

fn decode_parameter_name(value: &str) -> String {
    let mut decoded = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(character) = chars.next() {
        if character == '%' {
            let mut look = chars.clone();
            if let (Some(high), Some(low)) = (
                look.next().and_then(|c| c.to_digit(16)),
                look.next().and_then(|c| c.to_digit(16)),
            ) {
                decoded.push(char::from((high * 16 + low) as u8));
                chars = look;
                continue;
            }
        }
        decoded.push(character);
    }
    decoded
}

fn saved_settings(member: &Entry) -> Option<Settings> {
    let launch = member.settings.last_launch.as_ref()?;
    let object = launch.as_object()?;
    if object.keys().any(|key| {
        !["command", "args", "env", "policy_env", "owner_pubkey"].contains(&key.as_str())
    }) || !launch["args"].as_array()?.is_empty()
        || launch["policy_env"]
            .as_object()?
            .values()
            .any(|value| !value.is_string())
    {
        return None;
    }

    let runtime = match launch["command"].as_str()? {
        "codex-acp" => "codex",
        "claude-agent-acp" => "claude",
        "agy" => "gemini",
        "buzz-agent" => "buzz-agent",
        _ => return None,
    };
    let model_key = harness(runtime).model_env;
    let value = Settings {
        runtime: runtime.into(),
        model: launch["policy_env"][model_key].as_str().map(str::to_owned),
        effort: launch["policy_env"]["BUZZ_ACP_EFFORT_LEVEL"]
            .as_str()
            .map(str::to_owned),
        fast: launch["policy_env"]["BUZZ_ACP_FAST_MODE"] == "on",
        instructions: launch["policy_env"]["BUZZ_ACP_SYSTEM_PROMPT"]
            .as_str()
            .unwrap_or_default()
            .into(),
        environment: serde_json::from_value(launch["env"].clone()).ok()?,
    };
    value.validate().ok()?;
    Some(value)
}

fn summary(member: &Entry) -> Value {
    let known = saved_settings(member);
    let applied = known
        .as_ref()
        .and_then(|_| {
            member
                .settings
                .applied
                .clone()
                .filter(|settings| settings.validate().is_ok())
        })
        .or(known);
    json!({"pubkey": member.pubkey, "name": member.name, "revision": member.settings.revision,
        "desired": member.settings.desired.as_ref().filter(|settings| settings.validate().is_ok()).or(applied.as_ref()), "applied": applied,
        "known": saved_settings(member).is_some(), "pending": member.settings.pending.is_some(), "applyStatus": if member.settings.pending.is_some() { "uncertain" } else if member.settings.retry.is_some() { "refused" } else { "idle" }})
}

fn locate(
    directory: &Path,
    relay: &str,
    owner: &str,
    manager: &str,
    agent: &str,
) -> Result<PathBuf, CliError> {
    let files = match std::fs::read_dir(directory) {
        Ok(files) => files,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(recovery()),
        Err(_) => return Err(CliError::Other("could not read agent journals".into())),
    };
    let mut found = None;
    for (index, file) in files.enumerate() {
        if index >= 2_000 {
            return Err(CliError::Other("too many agent journal files".into()));
        }
        let file = file.map_err(|_| CliError::Other("could not list agent journals".into()))?;
        let sample = Journal::path(directory, "", relay, owner);
        let suffix = sample
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(recovery)?;
        if !file.file_name().to_string_lossy().ends_with(suffix)
            || !file
                .file_type()
                .map_err(|_| CliError::Other("could not inspect agent journal".into()))?
                .is_file()
        {
            continue;
        }
        let Some(journal) = Journal::load(&file.path())? else {
            continue;
        };
        if journal.relay == relay
            && journal.owner == owner
            && journal.manager.as_deref() == Some(manager)
            && journal
                .members
                .iter()
                .any(|member| member.pubkey == agent && member.deployed)
        {
            if found.is_some() {
                return Err(CliError::Conflict(
                    "agent appears in multiple journals; reconcile before editing".into(),
                ));
            }
            found = Some(file.path());
        }
    }
    found.ok_or_else(recovery)
}

fn recovery() -> CliError {
    CliError::Usage("agent settings require the original enrolled host's journal and agent signer, or its private backup; existing hosted providers remain usable".into())
}

/// Read, save, or apply one locally registered agent without changing its identity.
pub(in crate::commands::paseo) async fn run(
    client: &BuzzClient,
    manager: &Manager,
    directory: &Path,
    agent: &PublicKey,
    action: &str,
    input: &str,
    expected_revision: Option<u64>,
) -> Result<Value, CliError> {
    let owner = client.keys().public_key();
    let path = locate(
        directory,
        client.relay_url(),
        &owner.to_hex(),
        &manager.manager.to_hex(),
        &agent.to_hex(),
    )?;
    let _lock = JournalLock::acquire(&path)?;
    let mut journal = Journal::load(&path)?.ok_or_else(recovery)?;
    // Recheck scope under the lock, before accepting any mutation.
    if journal.owner != owner.to_hex()
        || journal.relay != client.relay_url()
        || journal.manager.as_deref() != Some(&manager.manager.to_hex())
    {
        return Err(recovery());
    }
    let index = journal
        .members
        .iter()
        .position(|member| member.pubkey == agent.to_hex() && member.deployed)
        .ok_or_else(recovery)?;
    let keys = Keys::parse(&journal.members[index].nsec).map_err(|_| recovery())?;
    if keys.public_key() != *agent {
        return Err(recovery());
    }
    if buzz_sdk::nip_oa::verify_auth_tag(&journal.members[index].auth_tag, agent)
        .map_err(|_| recovery())?
        != owner
    {
        return Err(recovery());
    }
    journal.members[index].settings = load_state(&path, &journal, index)?;
    if action == "show" {
        return Ok(summary(&journal.members[index]));
    }
    if action == "save" {
        let save: Save = serde_json::from_str(input)
            .map_err(|_| CliError::Usage("invalid agent settings input".into()))?;
        save.settings.validate()?;
        let known = saved_settings(&journal.members[index]).is_some();
        let state = &mut journal.members[index].settings;
        if state.pending.is_some() {
            return Err(CliError::Conflict(
                "retry the uncertain apply before changing saved settings".into(),
            ));
        }
        if state.revision != save.revision {
            return Err(CliError::Conflict(
                "agent settings changed; refresh before saving".into(),
            ));
        }
        if !known && !save.replace_unknown {
            return Err(CliError::Usage(
                "confirm replacement of unknown legacy settings".into(),
            ));
        }
        state.desired = Some(save.settings);
        state.retry = None;
        state.revision = state
            .revision
            .checked_add(1)
            .ok_or_else(|| CliError::Other("agent settings revision exhausted".into()))?;
        save_state(&path, &journal, index)?;
        return Ok(summary(&journal.members[index]));
    }
    if action != "apply" && action != "prepare" {
        return Err(CliError::Usage("unknown agent settings action".into()));
    }
    if expected_revision != Some(journal.members[index].settings.revision) {
        return Err(CliError::Conflict(
            "agent settings changed; refresh before applying".into(),
        ));
    }
    if journal.members[index].settings.applied_revision
        == Some(journal.members[index].settings.revision)
        && journal.members[index].settings.pending.is_none()
    {
        save_state(&path, &journal, index)?;
        return Ok(if action == "prepare" {
            json!({"prepared": true, "already_applied": true, "settings": summary(&journal.members[index])})
        } else {
            json!({"applied": true, "settings": summary(&journal.members[index]), "paseo_sync": null})
        });
    }
    let channel = journal.channel_id.ok_or_else(recovery)?;
    let entry = &journal.members[index];
    if entry.settings.pending.is_none() {
        let pending = if let Some(retry) = entry.settings.retry.clone() {
            retry
        } else {
            let desired = entry
                .settings
                .desired
                .clone()
                .ok_or_else(|| CliError::Usage("save settings before applying".into()))?;
            desired.validate()?;
            let persona = Member {
                name: entry.name.clone(),
                runtime: desired.runtime.clone(),
                instructions: desired.instructions.clone(),
                model: None,
                effort: None,
                about: None,
                avatar: None,
            };
            let request_id = Uuid::new_v4().to_string();
            let message = format!(
                "Verify updated agent settings for {} ({request_id}). Reply with a one-line hello.",
                persona.name
            );
            let builder = buzz_sdk::build_message(channel, &message, None, &[], false, &[], &[])
                .map_err(|_| CliError::Other("could not build settings verification".into()))?;
            let welcome = client.sign_event(builder)?;
            let pending = Pending {
                launch: desired.launch(
                    entry,
                    &owner,
                    if saved_settings(entry).is_some() {
                        entry.settings.last_launch.as_ref()
                    } else {
                        None
                    },
                ),
                settings: desired,
                welcome: serde_json::to_value(welcome).map_err(|_| {
                    CliError::Other("could not record settings verification".into())
                })?,
                request_id,
                refused: false,
            };
            let validation = Deploy {
                member: &persona,
                keys: &keys,
                auth_tag: &entry.auth_tag,
                channel,
                welcome: serde_json::from_value(pending.welcome.clone())
                    .map_err(|_| CliError::Other("could not validate verification event".into()))?,
                request_id: &pending.request_id,
            };
            let payload = deploy_payload(client, manager, &validation, pending.launch.clone())?;
            let request =
                buzz_session_control::Request::new(Op::Deploy, pending.request_id.clone(), payload);
            buzz_session_control::build_request(&keys, &manager.manager, Some(&entry.auth_tag), &request, nostr::Timestamp::now()).map_err(|_| CliError::Usage("agent settings request is too large or invalid; shorten instructions and save again".into()))?;
            pending
        };
        journal.members[index].settings.retry = None;
        journal.members[index].settings.pending = Some(pending);
        save_state(&path, &journal, index)?;
    }
    if action == "prepare" {
        // An earlier process may have renamed this record but died before
        // syncing its directory. Recommit before acknowledging a retry.
        save_state(&path, &journal, index)?;
        return Ok(
            json!({"prepared": true, "already_applied": false, "settings": summary(&journal.members[index])}),
        );
    }
    if let Some(pending) = &mut journal.members[index].settings.pending {
        pending.refused = false;
    }
    save_state(&path, &journal, index)?;
    let entry = &journal.members[index];
    let pending = entry
        .settings
        .pending
        .clone()
        .ok_or_else(|| CliError::Other("missing saved apply request".into()))?;
    let persona = Member {
        name: entry.name.clone(),
        runtime: pending.settings.runtime.clone(),
        instructions: pending.settings.instructions.clone(),
        model: None,
        effort: None,
        about: None,
        avatar: None,
    };
    let target = Deploy {
        member: &persona,
        keys: &keys,
        auth_tag: &entry.auth_tag,
        channel,
        welcome: serde_json::from_value(pending.welcome.clone())
            .map_err(|_| CliError::Other("invalid saved verification event".into()))?,
        request_id: &pending.request_id,
    };
    match deploy(client, manager, target, pending.launch.clone()).await {
        Ok(warning) => {
            let entry = &mut journal.members[index];
            entry.runtime = Some(pending.settings.runtime.clone());
            entry.settings.applied = Some(pending.settings);
            entry.settings.applied_revision = Some(entry.settings.revision);
            entry.settings.last_launch = Some(pending.launch);
            entry.settings.pending = None;
            save_state(&path, &journal, index)?;
            Ok(
                json!({"settings": summary(&journal.members[index]), "applied": true, "paseo_sync": warning}),
            )
        }
        Err(error) => {
            // Unknown outcomes retain the exact signed event and request ID.
            // A definitive reply retries its same thread with a new request ID.
            if error.to_string().starts_with(super::super::REFUSED) {
                if let Some(mut pending) = journal.members[index].settings.pending.take() {
                    pending.request_id = Uuid::new_v4().to_string();
                    pending.refused = true;
                    journal.members[index].settings.retry = Some(pending);
                }
                save_state(&path, &journal, index)?;
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Settings {
        Settings {
            runtime: "codex".into(),
            model: Some("model-fixture".into()),
            effort: Some("high".into()),
            fast: true,
            instructions: "Test instructions".into(),
            environment: BTreeMap::from([("TZ".into(), "UTC".into())]),
        }
    }

    #[test]
    fn settings_cannot_override_identity_process_or_credentials() {
        let valid = config();
        valid.validate().unwrap();
        for key in [
            "BUZZ_PRIVATE_KEY",
            "BUZZ_RELAY_URL",
            "BUZZ_AUTH_TAG",
            "BUZZ_ACP_RESPOND_TO",
            "PATH",
            "NODE_OPTIONS",
            "OPENAI_API_KEY",
            "BUZZ_ACP_MODEL",
        ] {
            let mut invalid = valid.clone();
            invalid.environment.insert(key.into(), "fixture".into());
            assert!(invalid.validate().is_err(), "{key}");
        }
        let mut other = valid.clone();
        other.runtime = "claude".into();
        other.effort = Some("max".into());
        other.validate().unwrap();
    }
}

#[cfg(test)]
mod policy_fixture {
    use super::*;
    #[test]
    fn environment_policy_matches_the_shared_plugin_fixture() {
        let cases: Vec<Value> = serde_json::from_str(include_str!(
            "../../../../../test-fixtures/paseo-agent-environment.json"
        ))
        .unwrap();
        for case in cases {
            let value = Settings {
                runtime: "codex".into(),
                model: None,
                effort: None,
                fast: false,
                instructions: String::new(),
                environment: BTreeMap::from([(
                    case["name"].as_str().unwrap().into(),
                    case["value"].as_str().unwrap().into(),
                )]),
            };
            assert_eq!(
                value.validate().is_ok(),
                case["allowed"].as_bool().unwrap(),
                "environment fixture rejected or accepted incorrectly"
            );
        }
    }
}

#[cfg(test)]
mod legacy_view_tests {
    use super::*;
    #[test]
    fn unsupported_snapshot_requires_replacement_without_exposing_environment() {
        let mut member: Entry = serde_json::from_value(json!({"name":"fixture", "pubkey":"a".repeat(64), "nsec":"SYNTHETIC_ONLY", "auth_tag":"SYNTHETIC_ONLY"})).unwrap();
        member.settings.last_launch = Some(
            json!({"command":"codex-acp", "args":[], "env":{"UNSAFE_TOKEN":"SYNTHETIC_PRIVATE_VALUE"}, "policy_env":{},"owner_pubkey":"a".repeat(64)}),
        );
        let view = summary(&member);
        assert_eq!(view["known"], false);
        assert_eq!(view["desired"], Value::Null);
        assert_eq!(view["applied"], Value::Null);
        assert!(!view.to_string().contains("UNSAFE_TOKEN"));
        assert!(!view.to_string().contains("SYNTHETIC_PRIVATE_VALUE"));
        member.settings.last_launch.as_mut().unwrap()["env"] = json!({"FEATURE_FLAG":"fixture"});
        assert_eq!(summary(&member)["known"], true);
        member.settings.last_launch.as_mut().unwrap()["args"] = json!(["unrepresentable"]);
        assert_eq!(summary(&member)["known"], false);
    }

    #[test]
    fn a_gemini_launch_reads_back_as_the_gemini_runtime() {
        let mut member: Entry = serde_json::from_value(json!({"name":"fixture", "pubkey":"a".repeat(64), "nsec":"SYNTHETIC_ONLY", "auth_tag":"SYNTHETIC_ONLY"})).unwrap();
        member.settings.last_launch = Some(
            json!({"command":"agy", "args":[], "env":{}, "policy_env":{"BUZZ_ACP_MODEL":"gemini-4-neon"},"owner_pubkey":"a".repeat(64)}),
        );
        let saved = saved_settings(&member).unwrap();
        assert_eq!(saved.runtime, "gemini");
        assert_eq!(saved.model.as_deref(), Some("gemini-4-neon"));
        saved.validate().unwrap();
    }
}
