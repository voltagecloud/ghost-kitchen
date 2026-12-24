//! Collect the developer profile that `enroll` stores, from a terminal.
//!
//! Only non-secret values are prefilled: the Git email from `git config`, the
//! GitHub login and name from the token the developer types, and the shared
//! via profile. Every credential is typed without echo, sent only inside the
//! encrypted enroll request, and never written to disk or output.

use std::{
    collections::HashMap,
    io::{BufRead, Write},
};

use serde_json::{json, Map, Value};
use zeroize::{Zeroize, Zeroizing};

use crate::error::CliError;

/// The shared via profile from `voltage/remote-agents.md` ("Shared via
/// profile"). It holds only `op://` references. A test keeps it identical to
/// the runbook.
pub(super) const SHARED_VIA_PROFILE: &str = include_str!("shared-via-profile.toml");

const GITHUB_HELP: &str = "\
GitHub token for your agents (fine-grained).
  Create it at https://github.com/settings/personal-access-tokens/new
  Choose the organization that owns your repositories. Select only the repositories your agents need.
  Contents and Pull requests: Read and write. Workflows: Read and write only if
  agents may change .github/workflows. Account permissions: none.
  If the organization requires approval, the token stays pending until an owner approves it.";

const OP_HELP: &str = "\
1Password service account token (ops_...), so agents can read the Example Agents vault.
  1Password: Developer -> Infrastructure Secrets Management -> Other -> Service Account.
  Give it read access to Example Agents only, and set an expiry and rotation schedule.
  No permission to create one? Ask a 1Password admin to create it and share the token in 1Password.
  Guide: https://developer.1password.com/docs/service-accounts/get-started/";

/// Model credentials in prompt order: (profile key, label, where to get it).
const MODELS: [(&str, &str, &str); 5] = [
    (
        "claude_oauth_token",
        "Claude subscription token (sk-ant-oat01-...)",
        "Run `claude setup-token`, sign in to claude.ai with your Voltage account, and approve.\n  \
         Enables the Claude personal assistant in Paseo. A Codex access token enables the ChatGPT alternative.",
    ),
    (
        "anthropic_api_key",
        "Anthropic API key",
        "Only if you do not use a Claude subscription token: https://console.anthropic.com/settings/keys",
    ),
    (
        "codex_access_token",
        "Codex access token (at-...)",
        "Workspace admins create it at https://chatgpt.com/admin/access-tokens (Codex scope, longest validity).",
    ),
    (
        "openai_api_key",
        "OpenAI API key",
        "Only if you do not use a Codex access token: https://platform.openai.com/api-keys",
    ),
    (
        "openrouter_api_key",
        "OpenRouter API key",
        "Optional, for the Buzz agent harness: https://openrouter.ai/keys",
    ),
];

/// Pairs of model credentials a profile may hold only one of.
const EXCLUSIVE: [(&str, &str); 2] = [
    ("claude_oauth_token", "anthropic_api_key"),
    ("codex_access_token", "openai_api_key"),
];

pub(super) const PASEO_GIT_HELP: &str = "\
Paseo GitHub read token (optional): lets your Paseo daemon read code.
  Create a separate fine-grained token at https://github.com/settings/personal-access-tokens/new
  Repository access: only the repositories Paseo should read.
  Contents and Pull requests: Read-only. Nothing else.
  Only your daemon receives it; it never enters your agent profile.";

/// Terminal input. A trait so tests can script a session.
pub(super) trait Prompt {
    /// Optional Sandbox via file selected by a trusted structured-input caller.
    fn via_profile_text(&mut self) -> Option<String> {
        None
    }
    /// Legacy structured CLI callers may select a local via file.
    fn via_profile_path(&mut self) -> Option<String> {
        None
    }
    /// Optional Git identity replacements from a trusted structured-input caller.
    fn git_identity(&mut self) -> (Option<String>, Option<String>) {
        (None, None)
    }
    /// Structured callers supply via TOML directly; terminal callers select a file.
    fn inline_via(&self) -> bool {
        false
    }
    /// Optional explicit ChatGPT disconnect from a trusted local caller.
    fn disconnect_chatgpt(&mut self) -> bool {
        false
    }
    /// Consume a dedicated login only for its original owner and approved target.
    fn chatgpt_login(
        &mut self,
        _owner: &str,
        _relay: &str,
        _manager: &str,
    ) -> Result<Option<Value>, CliError> {
        Ok(None)
    }
    /// Print guidance to the developer.
    fn note(&mut self, text: &str);
    /// Read a line; empty input returns `default`.
    fn line(&mut self, field: &str, label: &str, default: Option<&str>)
        -> Result<String, CliError>;
    /// Read a value without echo; empty input returns `None`.
    fn secret(&mut self, field: &str, label: &str) -> Result<Option<String>, CliError>;
}

/// The interactive terminal: guidance and prompts on stderr, secrets
/// without echo.
pub(super) struct Terminal;

impl Prompt for Terminal {
    fn note(&mut self, text: &str) {
        eprintln!("\n{text}");
    }

    fn line(
        &mut self,
        _field: &str,
        label: &str,
        default: Option<&str>,
    ) -> Result<String, CliError> {
        match default {
            Some(default) => eprint!("{label} [{default}]: "),
            None => eprint!("{label}: "),
        }
        std::io::stderr().flush().ok();
        let mut input = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut input)
            .map_err(|error| CliError::Other(format!("could not read input: {error}")))?;
        let input = input.trim();
        Ok(if input.is_empty() {
            default.unwrap_or_default().to_owned()
        } else {
            input.to_owned()
        })
    }

    fn secret(&mut self, _field: &str, label: &str) -> Result<Option<String>, CliError> {
        let value = rpassword::prompt_password(format!("{label}: "))
            .map_err(|error| CliError::Other(format!("could not read input: {error}")))?;
        let value = value.trim().to_owned();
        Ok((!value.is_empty()).then_some(value))
    }
}

/// Structured input for a trusted local UI.
pub(super) struct Inputs(HashMap<String, String>, bool, bool);

impl Inputs {
    #[cfg(test)]
    pub(super) fn parse(text: &str) -> Result<Self, CliError> {
        Self::parse_mode(text, false)
    }
    #[cfg(test)]
    pub(super) fn parse_inline(text: &str) -> Result<Self, CliError> {
        Self::parse_mode(text, true)
    }
    #[cfg(test)]
    fn parse_mode(text: &str, inline: bool) -> Result<Self, CliError> {
        let mut inputs = Self::parse_shape(text, inline)?;
        inputs.validate_mode(inline)?;
        Ok(inputs)
    }

    /// Parse local command syntax without consuming or validating credentials.
    pub(super) fn parse_shape(text: &str, inline: bool) -> Result<Self, CliError> {
        let inputs = Self(
            serde_json::from_str(text).map_err(|_| {
                CliError::Usage("setup stdin must contain a JSON object of string values".into())
            })?,
            inline,
            inline,
        );
        for field in inputs.0.keys() {
            if !matches!(
                field.as_str(),
                "github_token"
                    | "github_owner"
                    | "github_owner_token"
                    | "git_name"
                    | "git_email"
                    | "op_token"
                    | "paseo_github_read_token"
                    | "codex_login"
                    | "codex_login_owner"
                    | "codex_login_relay"
                    | "codex_login_manager"
                    | "disconnect_chatgpt"
                    | "via_profile"
                    | "paseo_via_profile"
                    | "paseo_op_token"
            ) && !MODELS.iter().any(|(key, ..)| *key == field)
            {
                return Err(CliError::Usage(
                    "setup stdin contains an unknown field".into(),
                ));
            }
        }
        Ok(inputs)
    }

    /// Validate credential/configuration semantics only after manager preflight.
    pub(super) fn validate_mode(&mut self, inline: bool) -> Result<(), CliError> {
        let named = |field| self.0.get(field).is_some_and(|v| !v.trim().is_empty());
        if named("github_owner") != named("github_owner_token") {
            return Err(CliError::Usage(
                "enter both a GitHub owner and its token, or neither".into(),
            ));
        }
        for field in ["via_profile", "paseo_via_profile"]
            .into_iter()
            .filter(|_| inline)
        {
            if let Some(value) = self
                .0
                .get(field)
                .filter(|value| !value.trim().is_empty() && value.as_str() != "CLEAR")
            {
                validate_via(value)?;
            }
        }
        if !inline {
            self.1 = self
                .0
                .get("via_profile")
                .is_some_and(|value| validate_via(value).is_ok());
            self.2 = self
                .0
                .get("paseo_via_profile")
                .is_some_and(|value| validate_via(value).is_ok());
        }
        Ok(())
    }

    fn take(&mut self, field: &str) -> Option<String> {
        let value = Zeroizing::new(self.0.remove(field)?);
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    }
}

impl Drop for Inputs {
    fn drop(&mut self) {
        self.0.values_mut().for_each(Zeroize::zeroize);
    }
}

impl Prompt for Inputs {
    fn chatgpt_login(
        &mut self,
        owner: &str,
        relay: &str,
        manager: &str,
    ) -> Result<Option<Value>, CliError> {
        let cache = self.take("codex_login");
        let bound_owner = self.take("codex_login_owner");
        let bound_relay = self.take("codex_login_relay");
        let bound_manager = self.take("codex_login_manager");
        let invalid = || {
            CliError::Usage(
                "ChatGPT login owner or approved staging destination changed; sign in again".into(),
            )
        };
        if cache.is_none()
            && bound_owner.is_none()
            && bound_relay.is_none()
            && bound_manager.is_none()
        {
            return Ok(None);
        }
        if bound_owner.as_deref() != Some(owner)
            || !bound_relay.as_deref().is_some_and(|bound| {
                crate::client::normalize_relay_url(bound)
                    == crate::client::normalize_relay_url(relay)
            })
            || bound_manager.as_deref() != Some(manager)
            || !super::device_login::allowed_target(relay, manager)
        {
            return Err(invalid());
        }
        let cache = Zeroizing::new(cache.ok_or_else(invalid)?);
        let value = super::device_login::parse_cache(&cache)?.to_value()?;
        Ok(Some(value))
    }
    fn inline_via(&self) -> bool {
        self.2
    }
    fn disconnect_chatgpt(&mut self) -> bool {
        self.take("disconnect_chatgpt").as_deref() == Some("yes")
    }
    fn git_identity(&mut self) -> (Option<String>, Option<String>) {
        (self.take("git_name"), self.take("git_email"))
    }
    fn via_profile_text(&mut self) -> Option<String> {
        if self.1 {
            self.take("via_profile")
        } else {
            None
        }
    }
    fn via_profile_path(&mut self) -> Option<String> {
        if self.1 {
            None
        } else {
            self.take("via_profile")
        }
    }
    fn note(&mut self, _text: &str) {}

    fn line(
        &mut self,
        field: &str,
        _label: &str,
        default: Option<&str>,
    ) -> Result<String, CliError> {
        Ok(self
            .take(field)
            .unwrap_or_else(|| default.unwrap_or_default().to_owned()))
    }

    fn secret(&mut self, field: &str, _label: &str) -> Result<Option<String>, CliError> {
        Ok(self.take(field))
    }
}

/// Validate inline via configuration before any manager operation.
pub(super) fn validate_via(value: &str) -> Result<(), CliError> {
    let invalid = || {
        CliError::Usage("via configuration must be valid TOML with providers and services".into())
    };
    if value.len() > 65_536 {
        return Err(invalid());
    }
    let table: toml::Table = toml::from_str(value).map_err(|_| invalid())?;
    if !["providers", "services"].iter().all(|key| {
        table
            .get(*key)
            .is_some_and(|value| value.as_table().is_some_and(|table| !table.is_empty()))
    }) {
        return Err(invalid());
    }
    Ok(())
}

/// A GitHub user or organization name.
fn valid_owner(owner: &str) -> bool {
    (1..=39).contains(&owner.len())
        && !owner.starts_with('-')
        && !owner.ends_with('-')
        && owner
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
}

/// The owners with a stored agent token; `None` when the manager does not say.
pub(super) fn token_owners(stored: &Value) -> Option<Vec<&str>> {
    let owners = stored.pointer("/github/token_owners")?.as_array()?;
    Some(
        owners
            .iter()
            .filter_map(Value::as_str)
            .filter(|owner| valid_owner(owner))
            .collect(),
    )
}

/// One add, replace or remove of a per-owner agent token, as the partial
/// `github.owner_tokens` map; `None` when the developer names no owner. No
/// GitHub lookup: the profile's login stays the default token's.
fn owner_token_change(prompt: &mut dyn Prompt, update: bool) -> Result<Option<Value>, CliError> {
    let owner = prompt.line(
        "github_owner",
        "GitHub owner that needs its own agent token (Enter to skip)",
        None,
    )?;
    if owner.is_empty() {
        return Ok(None);
    }
    if !valid_owner(&owner) {
        return Err(CliError::Usage("invalid GitHub owner name".into()));
    }
    let label = if update {
        "Token for that owner (github_pat_..., or CLEAR to remove)"
    } else {
        "Token for that owner (github_pat_...)"
    };
    let token = prompt
        .secret("github_owner_token", label)?
        .ok_or_else(|| CliError::Usage("a token for that owner is required".into()))?;
    let change = if update && token == "CLEAR" {
        Value::Null
    } else if token.len() <= 2048
        && token.strip_prefix("github_pat_").is_some_and(|rest| {
            !rest.is_empty() && rest.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        })
    {
        Value::String(token)
    } else {
        return Err(CliError::Usage(
            "an owner token must be a fine-grained token (github_pat_...)".into(),
        ));
    };
    let mut changes = Map::new();
    // GitHub owner names are case-insensitive.
    changes.insert(owner.to_ascii_lowercase(), change);
    Ok(Some(Value::Object(changes)))
}

/// Extract only known presence metadata; the manager response also holds pairing secrets.
pub(super) fn presence(response: &Value) -> Result<Value, CliError> {
    let stored = response
        .get("profile")
        .filter(|value| value.is_null() || value.is_object())
        .ok_or_else(|| {
            CliError::Other("the manager returned no supported profile summary".into())
        })?;
    let present = |section: &str, key: &str| stored[section][key].as_bool();
    let daemon_presence = response["paseo"]
        .get("credential_presence")
        .or_else(|| response.get("daemon_credential_presence"));
    let daemon_present = |key: &str| daemon_presence.and_then(|p| p[key].as_bool());
    Ok(json!({
        "stored": stored.is_object(),
        "codex_login_pending": response["codex_login_pending"] == true,
        "paseo_github_read_token": daemon_present("github_read_token"),
        "paseo_via_profile": daemon_present("via_profile"),
        "paseo_op_token": daemon_present("op_token"),
        // The manager's enrolled gateway is public. Its pairing values stay out.
        "gateway_pubkey": response["paseo"]["gateway_pubkey"]
            .as_str()
            .and_then(|key| nostr::PublicKey::from_hex(key).ok())
            .map(|key| key.to_hex()),
        "github_login": stored["github"]["login"].as_str(),
        "git_name": stored["git"]["name"].as_str(),
        "git_email": stored["git"]["email"].as_str(),
        "github_token": present("github", "token"),
        "github_token_owners": token_owners(stored),
        "git_signing_key": present("git", "signing_key"),
        "via_profile": present("via", "profile"),
        "op_token": present("via", "op_token"),
        "codex_login": stored["codex_login"].as_bool(),
        "models": stored["models"].as_array().map(|models| models.iter()
            .filter_map(Value::as_str)
            .filter(|key| MODELS.iter().any(|(known, ..)| known == key))
            .collect::<Vec<_>>()),
    }))
}

/// Values the developer's machine already knows.
pub(super) struct Local {
    pub git_email: Option<String>,
    /// The via profile to enroll; the shared one unless overridden.
    pub via_profile: String,
    /// Whether the developer named the via profile (`--via-profile`), so an
    /// update replaces the stored one.
    pub via_explicit: bool,
}

impl Local {
    /// Merge an explicit CLI file's contents with validated inline UI configuration.
    pub(super) fn collect(via_profile: Option<String>, prompt: &mut dyn Prompt) -> Self {
        Self::detect(via_profile.or_else(|| prompt.via_profile_text()))
    }

    pub(super) fn detect(via_profile: Option<String>) -> Self {
        let git_email = std::process::Command::new("git")
            .args(["config", "--global", "user.email"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .map(|email| email.trim().to_owned())
            .filter(|email| !email.is_empty());
        Self {
            git_email,
            via_explicit: via_profile.is_some(),
            via_profile: via_profile.unwrap_or_else(|| SHARED_VIA_PROFILE.to_owned()),
        }
    }
}

/// The GitHub account a token belongs to.
pub(super) struct GithubUser {
    pub login: String,
    pub name: Option<String>,
}

/// Ask GitHub which account `token` belongs to, as the manager will.
pub(super) async fn github_user(api: &str, token: &str) -> Result<GithubUser, CliError> {
    let response = reqwest::Client::new()
        .get(format!("{}/user", api.trim_end_matches('/')))
        .bearer_auth(token)
        .header("User-Agent", "buzz-cli")
        .header("Accept", "application/vnd.github+json")
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|_| CliError::Other("could not reach GitHub to check the token; retry".into()))?;
    if !response.status().is_success() {
        return Err(CliError::Usage(
            "GitHub did not accept the token. Create a new fine-grained token and try again".into(),
        ));
    }
    let user: Value = response
        .json()
        .await
        .map_err(|_| CliError::Other("GitHub returned an unexpected response".into()))?;
    let login = user["login"]
        .as_str()
        .filter(|login| !login.is_empty())
        .ok_or_else(|| CliError::Other("GitHub returned no login for the token".into()))?;
    Ok(GithubUser {
        login: login.to_owned(),
        name: user["name"]
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned),
    })
}

/// Creates the agents' signing key for a GitHub login or developer ID.
pub(super) type Keygen = fn(&str) -> Result<SigningKey, CliError>;

/// A new Ed25519 commit-signing key for agents only.
pub(super) struct SigningKey {
    pub private: String,
    pub public: String,
}

/// Generate an OpenSSH Ed25519 key in memory, without host executables or files.
pub(super) fn generate_signing_key(login: &str) -> Result<SigningKey, CliError> {
    use ssh_key::{Algorithm, LineEnding, PrivateKey};

    let failed = |_| CliError::Other("could not create the agents' signing key".into());
    use rand::{
        rngs::{StdRng, SysRng},
        SeedableRng,
    };
    let mut random = StdRng::try_from_rng(&mut SysRng).map_err(|_| {
        CliError::Other("could not obtain OS randomness for the agents' signing key".into())
    })?;
    let mut key = PrivateKey::random(&mut random, Algorithm::Ed25519).map_err(failed)?;
    key.set_comment(format!("buzz-agents {login}"));
    Ok(SigningKey {
        private: key.to_openssh(LineEnding::LF).map_err(failed)?.to_string(),
        public: key.public_key().to_openssh().map_err(failed)?,
    })
}

/// Add the agents' public signing key to the developer's GitHub account with
/// `gh`, returning whether it worked. On failure, show the manual steps.
pub(super) fn add_signing_key(prompt: &mut dyn Prompt, public: &str) -> bool {
    let added = run_gh_with_deadline(public, std::time::Duration::from_secs(60));
    if added {
        prompt
            .note("Added your agents' signing key to GitHub; their commits will show as Verified.");
    } else {
        prompt.note(&format!(
            "Add your agents' signing key to GitHub so their commits show as Verified:\n  \
             GitHub -> Settings -> SSH and GPG keys -> New SSH key, Key type: Signing Key, then paste:\n  {public}\n  \
             (Or install gh, run `gh auth login`, and run `buzz paseo setup --replace-signing-key` for a new key.)"
        ));
    }
    added
}

/// `gh ssh-key add` with `public` on stdin, killed if it outlives `deadline`
/// (for example, waiting on authentication), so setup always continues.
fn run_gh_with_deadline(public: &str, deadline: std::time::Duration) -> bool {
    let Ok(mut child) = std::process::Command::new("gh")
        .args([
            "ssh-key",
            "add",
            "-",
            "--type",
            "signing",
            "--title",
            "Buzz agents",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    // Dropping stdin closes it, so gh reads the key and continues.
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(public.as_bytes()).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
    }
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if started.elapsed() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(100))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// What the developer entered for one enroll request.
pub(super) struct Collected {
    /// The partial or complete profile.
    pub profile: Value,
    /// A new signing key's public half, to add to GitHub after enrolling.
    pub signing_public: Option<String>,
}

/// Collect a complete profile for a developer with nothing stored.
pub(super) async fn new_profile(
    prompt: &mut dyn Prompt,
    base: Map<String, Value>,
    local: &Local,
    github_api: &str,
    keygen: impl FnOnce(&str) -> Result<SigningKey, CliError>,
) -> Result<Collected, CliError> {
    prompt.note(
        "No agent profile is stored for you yet. Your remote agents and Paseo daemon use it.\n\
         Credentials are sent encrypted to the Sandbox manager only; nothing is saved locally.",
    );
    prompt.note(GITHUB_HELP);
    let token = prompt
        .secret("github_token", "GitHub token")?
        .ok_or_else(|| CliError::Usage("a GitHub token is required".into()))?;
    let user = github_user(github_api, &token).await?;
    prompt.note(&format!("GitHub account: {}", user.login));
    let owner_tokens = owner_token_change(prompt, false)?;
    let name = prompt.line(
        "git_name",
        "Git name for agent commits",
        Some(user.name.as_deref().unwrap_or(&user.login)),
    )?;
    prompt.note("Git email: a verified email on your GitHub account.");
    let email = prompt.line("git_email", "Git email", local.git_email.as_deref())?;
    if name.is_empty() || email.is_empty() {
        return Err(CliError::Usage("a Git name and email are required".into()));
    }
    prompt.note(OP_HELP);
    let op_token = prompt
        .secret("op_token", "1Password service account token")?
        .ok_or_else(|| CliError::Usage("a 1Password service account token is required".into()))?;
    let models = model_credentials(prompt, false)?;
    let key = keygen(&user.login)?;
    let mut profile = base;
    profile.insert(
        "git".into(),
        json!({"name": name, "email": email, "ssh_signing_key": key.private}),
    );
    let mut github = json!({"login": user.login, "token": token});
    if let Some(changes) = owner_tokens {
        github["owner_tokens"] = changes;
    }
    profile.insert("github".into(), github);
    profile.insert(
        "via".into(),
        json!({"profile": local.via_profile, "op_token": op_token}),
    );
    profile.insert("models".into(), Value::Object(models));
    Ok(Collected {
        profile: Value::Object(profile),
        signing_public: Some(key.public),
    })
}

/// Collect replacements for a stored profile; Enter keeps each value.
/// `local` supplies an explicitly named via profile; `keygen`, when given,
/// replaces the agents' signing key.
pub(super) async fn updated_profile(
    prompt: &mut dyn Prompt,
    base: Map<String, Value>,
    github_api: &str,
    local: &Local,
    keygen: Option<Keygen>,
) -> Result<Collected, CliError> {
    prompt.note("Press Enter to keep a stored value.");
    let mut profile = base;
    let mut signing_public = None;
    if let Some(keygen) = keygen {
        let developer = profile["developer"]
            .as_str()
            .unwrap_or("developer")
            .to_owned();
        let key = keygen(&developer)?;
        profile.insert("git".into(), json!({"ssh_signing_key": key.private}));
        signing_public = Some(key.public);
    }
    let (name, email) = prompt.git_identity();
    for (key, value) in [("name", name), ("email", email)] {
        if let Some(value) = value {
            if !profile.get("git").is_some_and(Value::is_object) {
                profile.insert("git".into(), json!({}));
            }
            profile["git"][key] = json!(value);
        }
    }
    prompt.note(GITHUB_HELP);
    let mut github = Map::new();
    if let Some(token) = prompt.secret("github_token", "New GitHub token")? {
        let user = github_user(github_api, &token).await?;
        github.insert("login".into(), json!(user.login));
        github.insert("token".into(), json!(token));
    }
    if let Some(changes) = owner_token_change(prompt, true)? {
        github.insert("owner_tokens".into(), changes);
    }
    if !github.is_empty() {
        profile.insert("github".into(), Value::Object(github));
    }
    prompt.note(OP_HELP);
    let mut via = Map::new();
    if let Some(op_token) = prompt.secret("op_token", "New 1Password service account token")? {
        via.insert("op_token".into(), Value::String(op_token));
    }
    if local.via_explicit {
        via.insert("profile".into(), Value::String(local.via_profile.clone()));
    }
    if !via.is_empty() {
        profile.insert("via".into(), Value::Object(via));
    }
    let models = model_credentials(prompt, true)?;
    if !models.is_empty() {
        profile.insert("models".into(), Value::Object(models));
    }
    Ok(Collected {
        profile: Value::Object(profile),
        signing_public,
    })
}

/// Ask for a missing Claude subscription token, which the Paseo assistant needs.
/// `api_key` says the profile holds an Anthropic API key, which a
/// subscription token replaces for the agents too.
pub(super) fn assistant_token(
    prompt: &mut dyn Prompt,
    base: Map<String, Value>,
    api_key: bool,
) -> Result<Option<Collected>, CliError> {
    let (key, label, help) = MODELS[0];
    let replaces = if api_key {
        "\nEntering one replaces your Anthropic API key: your Claude Code agents then use the subscription too."
    } else {
        ""
    };
    prompt.note(&format!(
        "Your profile has no Claude subscription token or Codex access token for a native Paseo assistant.{replaces}\n{label}: {help}"
    ));
    let Some(token) = prompt.secret(key, &format!("{label} (Enter to skip)"))? else {
        return Ok(None);
    };
    let mut profile = base;
    profile.insert("models".into(), json!({ key: token }));
    Ok(Some(Collected {
        profile: Value::Object(profile),
        signing_public: None,
    }))
}

fn model_credentials(
    prompt: &mut dyn Prompt,
    update: bool,
) -> Result<Map<String, Value>, CliError> {
    prompt.note(if update {
        "Model credentials: Enter keeps the stored value. Setting one of a pair replaces the other."
    } else {
        "Model credentials: press Enter to skip any you do not use."
    });
    let mut models = Map::new();
    for (key, label, help) in MODELS {
        prompt.note(&format!("{label}: {help}"));
        if let Some(value) = prompt.secret(key, label)? {
            models.insert(
                key.into(),
                if update && value == "CLEAR" {
                    Value::Null
                } else {
                    Value::String(value)
                },
            );
        }
    }
    if let Some((a, b)) = EXCLUSIVE.iter().find(|(a, b)| {
        models.get(*a).is_some_and(Value::is_string) && models.get(*b).is_some_and(Value::is_string)
    }) {
        return Err(CliError::Usage(format!("enter only one of {a} and {b}")));
    }
    Ok(models)
}

#[cfg(test)]
#[path = "profile_tests.rs"]
mod tests;
