//! Owner-signed work accounts and worker account lists
//! (`docs/work-account-routing.md`). Every action asks the Sandbox manager.
//! Responses are projected again, so unknown manager fields never reach the
//! plugin. Gemini sign-ins go only through the encrypted owner operation.
use super::*;
use buzz_session_control::work_accounts::{
    authorize_url_for, is_account_id, is_alias, is_attempt, is_level_name, is_provider,
    is_revision, is_subscription_token, is_user_code, routes_valid, Account,
    AccountRevisionRequest, AssignRoutesRequest, ConnectAccountRequest, CredentialPresence,
    DataTier, EnrollGeminiRequest, Entry, ListAccountsRequest, ListPolicy, ModelPolicy, Pool,
    ReadWorkerRequest, RenameAccountRequest, Route, RoutingPreviewRequest, SetAccountTierRequest,
    SetCredentialsRequest, SetDataTierRequest, SetDefaultRoutingRequest, SetLevelRequest,
    SetModelPolicyRequest, SetPoolRequest, SetTokenRequest, SetWorkerModeRequest,
    SignInAccountRequest, SignInCancelRequest, SignInCodeRequest, SignInRequest, WorkAccountAction,
    WorkerRoutingSetting, MAX_ACCOUNTS, PROVIDERS,
};

/// Most differing thread pins one `show` carries, matching the manager.
const MAX_PINS: usize = 20;

/// Run one action and print its projected JSON result.
pub(super) async fn run(
    manager: &Manager,
    agent: Option<PublicKey>,
    action: &str,
) -> Result<(), CliError> {
    let output = execute(manager, agent, action, || read_stdin(MAX_SETUP_INPUT_BYTES)).await?;
    println!("{output}");
    Ok(())
}

/// Run native Google sign-in in a private home and enroll it with the manager.
pub(super) async fn enroll_gemini(
    manager: &Manager,
    account: &str,
    revision: &str,
) -> Result<(), CliError> {
    if !is_account_id(account) || !is_revision(revision, false) {
        return Err(invalid_input());
    }
    let login = super::gemini_login::sign_in(std::path::Path::new("agy"))?;
    let action = WorkAccountAction::EnrollGemini(EnrollGeminiRequest {
        revision: revision.to_owned(),
        account: account.to_owned(),
        login: login.as_str().to_owned(),
    });
    let payload = serde_json::to_value(&action).map_err(|_| invalid_input())?;
    let result = manager
        .call(Op::WorkAccounts, payload, PROFILE_BUDGET)
        .await?;
    println!("{}", accounts(&result)?);
    Ok(())
}

async fn execute(
    manager: &Manager,
    agent: Option<PublicKey>,
    action: &str,
    input: impl FnOnce() -> Result<Zeroizing<String>, CliError>,
) -> Result<Value, CliError> {
    let relay = manager.relay().to_owned();
    let call = |payload: Value| manager.call(Op::WorkAccounts, payload, PROFILE_BUDGET);
    match (action, agent) {
        ("list", None) => {
            let payload = serde_json::to_value(WorkAccountAction::List(ListAccountsRequest {
                relay: None,
            }))
            .map_err(|_| invalid_input())?;
            accounts(&call(payload).await?)
        }
        // The roster's read: the accounts with their usage-limit resets, and
        // every worker with the accounts its list names. A manager that
        // predates it refuses the request; nothing falls back.
        ("roster", None) => {
            let payload = serde_json::to_value(WorkAccountAction::List(ListAccountsRequest {
                relay: Some(relay),
            }))
            .map_err(|_| invalid_input())?;
            roster(&call(payload).await?)
        }
        ("connect" | "rename" | "set-account-tier" | "revoke" | "discard" | "enable-codex", None) => {
            let payload = account_request(action, &input()?)?;
            accounts(&call(payload).await?)
        }
        ("pool", None) => {
            let payload = pool_request(&input()?)?;
            accounts(&call(payload).await?)
        }
        ("set-model-policy", None) => {
            let payload = model_policy_request(&input()?)?;
            accounts(&call(payload).await?)
        }
        ("set-level", Some(agent)) => {
            let payload = level_request(&input()?, agent, &relay)?;
            worker(&call(payload).await?, agent)
        }
        ("set-data-tier", Some(agent)) => {
            let payload = data_tier_request(&input()?, agent, &relay)?;
            worker(&call(payload).await?, agent)
        }
        ("set-credentials", None) => {
            let payload = credentials_request(&input()?)?;
            credentials_presence(&call(payload).await?)
        }
        ("set-token", None) => {
            let payload = token_request(&input()?)?;
            accounts(&call(payload).await?)
        }
        ("show", Some(agent)) => {
            let payload =
                serde_json::to_value(WorkAccountAction::Read(ReadWorkerRequest { agent, relay }))
                    .map_err(|_| invalid_input())?;
            worker(&call(payload).await?, agent)
        }
        ("assign", Some(agent)) => {
            let payload = assign_request(&input()?, agent, &relay)?;
            worker(&call(payload).await?, agent)
        }
        ("signin" | "renew" | "signin-status" | "signin-code" | "signin-cancel", None) => {
            let payload = signin_request(action, &input()?)?;
            signin(&call(payload).await?, action)
        }
        // Automatic routing. A manager that predates it refuses these
        // actions; nothing falls back.
        ("routing", None) => {
            let payload =
                serde_json::to_value(WorkAccountAction::Routing(RoutingPreviewRequest { relay }))
                    .map_err(|_| invalid_input())?;
            routing(&call(payload).await?)
        }
        ("set-default", None) => {
            let payload = default_request(&input()?)?;
            owner_default(&call(payload).await?)
        }
        ("set-mode", Some(agent)) => {
            let payload = mode_request(&input()?, agent, &relay)?;
            let response = call(payload).await?;
            let row = routing_row(&response["worker"])?;
            if row["agent"] != json!(agent) {
                return Err(unavailable());
            }
            Ok(json!({"worker": row}))
        }
        _ => Err(CliError::Usage(
            "work-accounts list, roster, connect, rename, set-account-tier, revoke, discard, pool, set-token, enable-codex, set-model-policy, set-credentials, routing, set-default, renew and signin take no --agent; show, assign, set-mode, set-level and set-data-tier require one"
                .into(),
        )),
    }
}

fn invalid_input() -> CliError {
    CliError::Usage("invalid work account request".into())
}

fn encode_action(action: &WorkAccountAction) -> Result<Value, CliError> {
    if !action.valid() {
        return Err(invalid_input());
    }
    serde_json::to_value(action).map_err(|_| invalid_input())
}

/// The manager payload for a store edit. `connect` takes
/// `{revision, provider, alias?}`, `rename` `{revision, account, alias}`, and
/// `revoke`, `discard`, or `enable-codex` `{revision, account}`. An empty revision creates the store.
/// Without an alias the manager names the account after its provider.
fn account_request(action: &str, input: &str) -> Result<Value, CliError> {
    let typed = match action {
        "connect" => WorkAccountAction::Connect(
            serde_json::from_str::<ConnectAccountRequest>(input).map_err(|_| invalid_input())?,
        ),
        "rename" => WorkAccountAction::Rename(
            serde_json::from_str::<RenameAccountRequest>(input).map_err(|_| invalid_input())?,
        ),
        "set-account-tier" => WorkAccountAction::SetAccountTier(
            serde_json::from_str::<SetAccountTierRequest>(input).map_err(|_| invalid_input())?,
        ),
        "revoke" => WorkAccountAction::Revoke(
            serde_json::from_str::<AccountRevisionRequest>(input).map_err(|_| invalid_input())?,
        ),
        "discard" => WorkAccountAction::Discard(
            serde_json::from_str::<AccountRevisionRequest>(input).map_err(|_| invalid_input())?,
        ),
        "enable-codex" => WorkAccountAction::EnableCodex(
            serde_json::from_str::<AccountRevisionRequest>(input).map_err(|_| invalid_input())?,
        ),
        _ => return Err(invalid_input()),
    };
    encode_action(&typed)
}

/// The manager's `set_token` payload for the owner's `{revision, account,
/// token}` input: a Claude `claude setup-token` token or a Codex workspace
/// access token for the owner's hosted Paseo assistant, or `null` to clear
/// it. The token comes only from stdin and is never printed; the manager
/// checks that it fits the account's provider.
fn token_request(input: &str) -> Result<Value, CliError> {
    let request: SetTokenRequest = serde_json::from_str(input).map_err(|_| invalid_input())?;
    let token = request
        .token
        .as_deref()
        .map(|s| Zeroizing::new(s.to_owned()));
    let token_valid = token.as_deref().is_none_or(|token| {
        is_subscription_token("claude", token) || is_subscription_token("codex", token)
    });
    if !token_valid {
        return Err(invalid_input());
    }
    encode_action(&WorkAccountAction::SetToken(request))
}

/// The manager's pool payload for the owner's `{revision, tiers}` input.
/// Empty tiers clear the pool.
fn pool_request(input: &str) -> Result<Value, CliError> {
    let request: SetPoolRequest = serde_json::from_str(input).map_err(|_| invalid_input())?;
    encode_action(&WorkAccountAction::Pool(request))
}

/// The manager's `set_model_policy` payload for `{revision, policy}`.
fn model_policy_request(input: &str) -> Result<Value, CliError> {
    let request: SetModelPolicyRequest =
        serde_json::from_str(input).map_err(|_| invalid_input())?;
    encode_action(&WorkAccountAction::SetModelPolicy(request))
}

/// The manager's `set_level` payload for `{revision, level}` on one persona.
fn level_request(input: &str, agent: PublicKey, relay: &str) -> Result<Value, CliError> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SetLevelInput {
        revision: String,
        #[serde(default)]
        level: Option<String>,
    }
    let request: SetLevelInput = serde_json::from_str(input).map_err(|_| invalid_input())?;
    encode_action(&WorkAccountAction::SetLevel(SetLevelRequest {
        agent,
        relay: relay.to_owned(),
        revision: request.revision,
        level: request.level,
    }))
}

/// The manager's `set_data_tier` payload for `{revision, data_tier}` on one worker.
fn data_tier_request(input: &str, agent: PublicKey, relay: &str) -> Result<Value, CliError> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SetDataTierInput {
        revision: String,
        #[serde(default)]
        data_tier: Option<DataTier>,
    }
    let request: SetDataTierInput = serde_json::from_str(input).map_err(|_| invalid_input())?;
    encode_action(&WorkAccountAction::SetDataTier(SetDataTierRequest {
        agent,
        relay: relay.to_owned(),
        revision: request.revision,
        data_tier: request.data_tier,
    }))
}

/// The manager's daemon-only `set_credentials` payload for
/// `{github_read_token?, via_profile?, op_token?}`. Credentials arrive only on
/// stdin and are never printed.
fn credentials_request(input: &str) -> Result<Value, CliError> {
    let value: Value = serde_json::from_str(input).map_err(|_| invalid_input())?;
    let object = value
        .as_object()
        .filter(|object| {
            !object.is_empty()
                && object.keys().all(|key| {
                    matches!(
                        key.as_str(),
                        "github_owner" | "github_read_token" | "via_profile" | "op_token"
                    )
                })
        })
        .ok_or_else(invalid_input)?;
    if let Some(owner) = object.get("github_owner") {
        if !object.contains_key("github_read_token")
            || !owner.as_str().is_some_and(super::profile::valid_owner)
        {
            return Err(invalid_input());
        }
    }
    if let Some(token) = object.get("github_read_token") {
        let ok = token.is_null()
            || token.as_str().is_some_and(|t| {
                t.starts_with("github_pat_")
                    && (12..=4096).contains(&t.len())
                    && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            });
        if !ok {
            return Err(invalid_input());
        }
    }
    match (object.get("via_profile"), object.get("op_token")) {
        (None, None) | (Some(Value::Null), Some(Value::Null)) => {}
        (Some(Value::String(profile)), Some(Value::String(token)))
            if !profile.trim().is_empty()
                && profile.len() <= 64 * 1024
                && !profile.contains('\0')
                && toml::from_str::<toml::Value>(profile).is_ok()
                && !token.is_empty()
                && token.len() <= 8192
                && token.bytes().all(|b| b.is_ascii_graphic()) => {}
        _ => return Err(invalid_input()),
    }
    encode_action(&WorkAccountAction::SetCredentials(SetCredentialsRequest {
        credentials: value,
    }))
}

/// Project only presence booleans from a `set_credentials` reply.
fn credentials_presence(response: &Value) -> Result<Value, CliError> {
    #[derive(serde::Deserialize, serde::Serialize)]
    struct Reply {
        credential_presence: CredentialPresence,
    }
    let parsed: Reply = serde_json::from_value(response.clone()).map_err(|_| unavailable())?;
    if !parsed
        .credential_presence
        .github_owners
        .iter()
        .all(|owner| super::profile::valid_owner(owner))
    {
        return Err(unavailable());
    }
    serde_json::to_value(parsed).map_err(|_| unavailable())
}

/// The manager's assign payload for the owner's `{revision, routes,
/// policy?}` input. Without `policy` the manager keeps the stored one.
fn assign_request(input: &str, agent: PublicKey, relay: &str) -> Result<Value, CliError> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct AssignInput {
        revision: String,
        routes: Vec<Entry>,
        #[serde(default)]
        policy: Option<ListPolicy>,
    }
    let assign: AssignInput = serde_json::from_str(input).map_err(|_| invalid_input())?;
    encode_action(&WorkAccountAction::Assign(AssignRoutesRequest {
        agent,
        relay: relay.to_owned(),
        revision: assign.revision,
        routes: assign.routes,
        policy: assign.policy,
    }))
}

/// The manager payload for the owner's `{revision, default}` input:
/// `auto` or `off`. The empty revision sets a default never set before.
fn default_request(input: &str) -> Result<Value, CliError> {
    let request: SetDefaultRoutingRequest =
        serde_json::from_str(input).map_err(|_| invalid_input())?;
    encode_action(&WorkAccountAction::SetDefault(request))
}

/// The manager payload for the owner's `{revision, mode}` input for one
/// worker: `auto`, `off`, or `default` to follow the owner's default.
fn mode_request(input: &str, agent: PublicKey, relay: &str) -> Result<Value, CliError> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ModeInput {
        revision: String,
        mode: WorkerRoutingSetting,
    }
    let request: ModeInput = serde_json::from_str(input).map_err(|_| invalid_input())?;
    encode_action(&WorkAccountAction::SetMode(SetWorkerModeRequest {
        agent,
        relay: relay.to_owned(),
        revision: request.revision,
        mode: request.mode,
    }))
}

/// A short code a manager reports, such as a reason a worker keeps its
/// developer profile.
fn is_code(code: &str) -> bool {
    (1..=40).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

/// The owner's default and its revision.
fn owner_default(response: &Value) -> Result<Value, CliError> {
    let default = response["default"]
        .as_str()
        .filter(|d| matches!(*d, "auto" | "off"))
        .ok_or_else(unavailable)?;
    let revision = response["default_revision"]
        .as_str()
        .filter(|r| is_revision(r, true))
        .ok_or_else(unavailable)?;
    Ok(json!({"default": default, "default_revision": revision}))
}

/// One worker's automatic routing row: its setting, what its launches use,
/// the accounts they use in order, and why a worker keeps its developer
/// profile. No other agent setting passes.
fn routing_row(row: &Value) -> Result<Value, CliError> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Row {
        agent: PublicKey,
        name: String,
        revision: String,
        setting: String,
        uses: String,
        #[serde(default)]
        provider: Option<String>,
        #[serde(default)]
        accounts: Vec<String>,
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        review: bool,
        #[serde(default)]
        level: Option<String>,
        #[serde(default)]
        data_tier: Option<DataTier>,
    }
    let row: Row = serde_json::from_value(row.clone()).map_err(|_| unavailable())?;
    let valid = !row.name.is_empty()
        && row.name.chars().count() <= 200
        && !row.name.chars().any(char::is_control)
        && is_revision(&row.revision, false)
        && matches!(row.setting.as_str(), "auto" | "off" | "default" | "custom")
        && matches!(
            row.uses.as_str(),
            "auto" | "developer" | "custom" | "unknown"
        )
        && row.provider.as_deref().is_none_or(is_provider)
        && row.accounts.len() <= MAX_ACCOUNTS
        && row.accounts.iter().all(|id| is_account_id(id))
        && row.reason.as_deref().is_none_or(is_code)
        && row.level.as_deref().is_none_or(is_level_name);
    if !valid {
        return Err(unavailable());
    }
    let mut output = json!({"agent": row.agent, "name": row.name, "revision": row.revision,
        "setting": row.setting, "uses": row.uses, "accounts": row.accounts, "review": row.review});
    if let Some(provider) = row.provider {
        output["provider"] = provider.into();
    }
    if let Some(reason) = row.reason {
        output["reason"] = reason.into();
    }
    if let Some(level) = row.level {
        output["level"] = level.into();
    }
    if let Some(data_tier) = row.data_tier {
        output["data_tier"] = json!(data_tier);
    }
    Ok(output)
}

/// The owner's automatic routing preview: the default and every worker's row.
fn routing(response: &Value) -> Result<Value, CliError> {
    let mut output = owner_default(response)?;
    let workers = response["workers"]
        .as_array()
        .filter(|workers| workers.len() <= MAX_WORKERS)
        .ok_or_else(unavailable)?
        .iter()
        .map(routing_row)
        .collect::<Result<Vec<Value>, CliError>>()?;
    output["workers"] = workers.into();
    output["workers_truncated"] = (response["workers_truncated"] == true).into();
    Ok(output)
}

/// The manager payload for a sign-in action on `{account}`. `signin` may
/// name `"flow": "browser"`; `signin-code` carries the `attempt` it is for
/// and one `code`, which is passed on and not kept; `signin-cancel` may
/// name the `attempt` to close.
fn signin_request(action: &str, input: &str) -> Result<Value, CliError> {
    let typed = match action {
        "signin" => WorkAccountAction::SignIn(
            serde_json::from_str::<SignInRequest>(input).map_err(|_| invalid_input())?,
        ),
        "renew" => WorkAccountAction::Renew(
            serde_json::from_str::<SignInAccountRequest>(input).map_err(|_| invalid_input())?,
        ),
        "signin-status" => WorkAccountAction::SignInStatus(
            serde_json::from_str::<SignInAccountRequest>(input).map_err(|_| invalid_input())?,
        ),
        "signin-code" => WorkAccountAction::SignInCode(
            serde_json::from_str::<SignInCodeRequest>(input).map_err(|_| invalid_input())?,
        ),
        "signin-cancel" => WorkAccountAction::SignInCancel(
            serde_json::from_str::<SignInCancelRequest>(input).map_err(|_| invalid_input())?,
        ),
        _ => return Err(invalid_input()),
    };
    encode_action(&typed)
}

/// Browser-flow sign-in states, in the order a sign-in moves through them.
const BROWSER_STATES: &[&str] = &[
    "starting",
    "waiting_for_browser",
    "waiting_for_code",
    "verifying",
    "ready",
    "failed",
    "expired",
    "needs_signin",
];

/// The projected sign-in reply. `signin` returns the one-time connect token
/// for the owner's terminal; it is not a Claude credential. A waiting runner
/// has a cluster address. Nothing else from the manager passes.
fn signin(response: &Value, action: &str) -> Result<Value, CliError> {
    let account = response["account"]
        .as_str()
        .filter(|a| is_account_id(a))
        .ok_or_else(unavailable)?;
    let state = response["state"].as_str().ok_or_else(unavailable)?;
    // Only a browser-flow reply carries `needs_code`.
    let browser = response.get("needs_code").is_some();
    let expected: &[&str] = match (action, browser) {
        ("signin", false) => &["starting"],
        ("signin-status", false) => &["starting", "waiting", "ready", "needs_signin"],
        // A cancel that finds the runner finished, or finished by another
        // read, reports the result instead.
        ("signin-cancel", false) => &["cancelled", "ready", "needs_signin"],
        ("signin" | "renew", true) => &["starting"],
        ("signin-status" | "signin-code" | "signin-cancel", true) => BROWSER_STATES,
        _ => &[],
    };
    if !expected.contains(&state) {
        return Err(unavailable());
    }
    let mut output = json!({"account": account, "state": state});
    if browser {
        let needs_code = response["needs_code"].as_bool().ok_or_else(unavailable)?;
        // Every browser-flow reply names its attempt (the runner's Pod UID).
        let attempt = response["attempt"]
            .as_str()
            .filter(|attempt| is_attempt(attempt))
            .ok_or_else(unavailable)?;
        output["attempt"] = attempt.into();
        output["needs_code"] = (needs_code && state == "waiting_for_code").into();
        if state.starts_with("waiting_for_") {
            let url = response["url"]
                .as_str()
                .and_then(|url| {
                    PROVIDERS
                        .iter()
                        .find_map(|provider| authorize_url_for(provider, url))
                })
                .ok_or_else(unavailable)?;
            output["url"] = url.into();
        }
        if state == "waiting_for_browser" {
            if let Some(code) = response.get("user_code") {
                let code = code
                    .as_str()
                    .filter(|code| is_user_code(code))
                    .ok_or_else(unavailable)?;
                output["user_code"] = code.into();
            }
        }
    } else if action == "signin" {
        let token = response["token"]
            .as_str()
            .filter(|t| t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(unavailable)?;
        output["token"] = token.into();
        output["port"] = signin_port(response)?.into();
    }
    if state == "waiting" {
        let address = response["address"]
            .as_str()
            .and_then(|a| a.parse::<std::net::IpAddr>().ok())
            .ok_or_else(unavailable)?;
        output["address"] = address.to_string().into();
        output["port"] = signin_port(response)?.into();
    }
    if let Some(plan) = response["subscription_type"].as_str() {
        if state == "ready"
            && !plan.is_empty()
            && plan.len() <= 32
            && plan
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            output["subscription_type"] = plan.into();
        }
    }
    Ok(output)
}

fn signin_port(response: &Value) -> Result<u16, CliError> {
    response["port"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p > 0)
        .ok_or_else(unavailable)
}

/// The owner's accounts, whether routing is enabled, and the store revision.
fn accounts(response: &Value) -> Result<Value, CliError> {
    let enabled = response["enabled"].as_bool().ok_or_else(unavailable)?;
    let revision = response["revision"]
        .as_str()
        .filter(|r| is_revision(r, true))
        .ok_or_else(unavailable)?;
    let mut plain_accounts = response["accounts"].clone();
    let mut resets = Vec::new();
    let mut needs_signin = Vec::new();
    for account in plain_accounts.as_array_mut().into_iter().flatten() {
        let reset = account
            .as_object_mut()
            .and_then(|account| account.remove("exhausted_until"));
        resets.push(match reset {
            None => None,
            Some(reset) => Some(reset.as_u64().ok_or_else(unavailable)?),
        });
        let flag = account
            .as_object_mut()
            .and_then(|account| account.remove("needs_signin"));
        needs_signin.push(match flag {
            None => None,
            Some(flag) => Some(flag.as_bool().ok_or_else(unavailable)?),
        });
    }
    let accounts: Vec<Account> =
        serde_json::from_value(plain_accounts).map_err(|_| unavailable())?;
    let valid = accounts.len() <= MAX_ACCOUNTS
        && accounts
            .iter()
            .all(|a| is_account_id(&a.id) && is_alias(&a.alias) && !a.provider.is_empty());
    // A manager with routing off reports no pool.
    let pool: Pool = match &response["pool"] {
        Value::Null => Pool::default(),
        pool => serde_json::from_value(pool.clone()).map_err(|_| unavailable())?,
    };
    let pooled = pool
        .tiers
        .iter()
        .flatten()
        .all(|id| accounts.iter().any(|a| &a.id == id));
    if !valid || !pool.valid() || !pooled {
        return Err(unavailable());
    }
    let mut output =
        json!({"enabled": enabled, "revision": revision, "accounts": accounts, "pool": pool});
    for ((account, reset), flag) in output["accounts"]
        .as_array_mut()
        .ok_or_else(unavailable)?
        .iter_mut()
        .zip(resets)
        .zip(needs_signin)
    {
        if let Some(reset) = reset {
            account["exhausted_until"] = reset.into();
        }
        if let Some(true) = flag {
            account["needs_signin"] = true.into();
        }
    }
    if let Some(policy) = response.get("model_policy").filter(|v| !v.is_null()) {
        let policy: ModelPolicy =
            serde_json::from_value(policy.clone()).map_err(|_| unavailable())?;
        if !policy.valid() {
            return Err(unavailable());
        }
        output["model_policy"] = json!(policy);
    }
    Ok(output)
}

/// Most workers one roster read carries, matching the manager.
const MAX_WORKERS: usize = 64;

/// The roster's account view: [`accounts`] with each account's usage-limit
/// reset beside it, the owner's workers with the account IDs their lists
/// name in order, and whether the marks could be read. No agent setting
/// other than its display name passes.
fn roster(response: &Value) -> Result<Value, CliError> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Worker {
        agent: PublicKey,
        name: String,
        accounts: Vec<String>,
    }
    let mut output = accounts(response)?;
    // A manager with routing off has no workers to report.
    let workers: Vec<Worker> = match &response["workers"] {
        Value::Null if output["enabled"] == false => Vec::new(),
        workers => serde_json::from_value(workers.clone()).map_err(|_| unavailable())?,
    };
    let valid = workers.len() <= MAX_WORKERS
        && workers.iter().all(|w| {
            !w.name.is_empty()
                && w.name.chars().count() <= 200
                && !w.name.chars().any(char::is_control)
                && w.accounts.len() <= buzz_session_control::work_accounts::MAX_ROUTES
                && w.accounts.iter().all(|id| is_account_id(id))
        });
    if !valid {
        return Err(unavailable());
    }
    output["workers"] = workers
        .into_iter()
        .map(|w| json!({"agent": w.agent, "name": w.name, "accounts": w.accounts}))
        .collect::<Vec<_>>()
        .into();
    output["workers_truncated"] = (response["workers_truncated"] == true).into();
    output["marks_unavailable"] = (response["marks_unavailable"] == true).into();
    Ok(output)
}

/// One worker's list, registration revision, and differing thread pins.
fn worker(response: &Value, agent: PublicKey) -> Result<Value, CliError> {
    let revision = response["revision"]
        .as_str()
        .filter(|r| is_revision(r, false))
        .ok_or_else(unavailable)?;
    let routes: Vec<Entry> =
        serde_json::from_value(response["routes"].clone()).map_err(|_| unavailable())?;
    let policy: ListPolicy = match &response["policy"] {
        Value::Null => ListPolicy::default(),
        policy => serde_json::from_value(policy.clone()).map_err(|_| unavailable())?,
    };
    let truncated = response["pins_truncated"]
        .as_bool()
        .ok_or_else(unavailable)?;
    let pins = response["pins"]
        .as_array()
        .filter(|pins| pins.len() <= MAX_PINS)
        .ok_or_else(unavailable)?
        .iter()
        .map(|pin| {
            let channel = pin["channel_id"]
                .as_str()
                .filter(|c| uuid::Uuid::parse_str(c).is_ok())
                .ok_or_else(unavailable)?;
            let root = pin["thread_root"]
                .as_str()
                .filter(|r| r.len() == 64 && r.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or_else(unavailable)?;
            let route = Route {
                provider: pin["provider"].as_str().ok_or_else(unavailable)?.into(),
                account: pin["account"].as_str().ok_or_else(unavailable)?.into(),
                model: None,
            };
            if !route.valid() {
                return Err(unavailable());
            }
            Ok(json!({"channel_id": channel, "thread_root": root,
                "provider": route.provider, "account": route.account}))
        })
        .collect::<Result<Vec<Value>, CliError>>()?;
    if !routes_valid(&routes) || response["agent"] != json!(agent) {
        return Err(unavailable());
    }
    let mut output = json!({"agent": agent, "revision": revision, "routes": routes, "policy": policy,
        "pins": pins, "pins_truncated": truncated});
    if let Some(providers) = response.get("compatible_providers") {
        let valid = providers.as_array().is_some_and(|list| {
            list.len() <= PROVIDERS.len()
                && list.iter().all(|v| v.as_str().is_some_and(is_provider))
        });
        if !valid {
            return Err(unavailable());
        }
        output["compatible_providers"] = providers.clone();
    }
    if let Some(level) = response.get("level").filter(|v| !v.is_null()) {
        let level = level
            .as_str()
            .filter(|l| is_level_name(l))
            .ok_or_else(unavailable)?;
        output["level"] = level.into();
    }
    if let Some(data_tier) = response.get("data_tier").filter(|v| !v.is_null()) {
        let data_tier: DataTier =
            serde_json::from_value(data_tier.clone()).map_err(|_| unavailable())?;
        output["data_tier"] = json!(data_tier);
    }
    Ok(output)
}

#[cfg(test)]
#[path = "work_accounts_tests.rs"]
mod tests;
