//! Owner-only Paseo onboarding over the encrypted Sandbox manager operations.
use std::{
    io::{IsTerminal, Read},
    time::Duration,
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use buzz_core::dispatch::{DispatchRequest, DispatchResult};
use buzz_session_control::{
    build_request, open_reply, ManagerError, Op, ReplyStatus, Request, Status, KIND,
};
use buzz_ws_client::{NostrWsConnection, RelayMessage};
use nostr::{Keys, PublicKey, Timestamp};
use qrcode::{render::unicode::Dense1x2, EcLevel, QrCode};
use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::{client::BuzzClient, error::CliError};

#[derive(clap::Subcommand)]
pub(crate) enum PaseoCmd {
    /// Submit one private signed dispatch decision over the event bridge.
    OrderUp {
        #[arg(long)]
        request: String,
    },
    /// Check this gateway's delegated posting access for a single linked read.
    LinkedRead {
        #[arg(long)]
        owner: PublicKey,
        #[arg(long)]
        channel: uuid::Uuid,
        #[arg(long)]
        request: uuid::Uuid,
    },
    /// Read mentions in the owner's workspace channels.
    Inbox(inbox::InboxArgs),
    /// Stream a line for each new reply in chosen threads until interrupted.
    Replies(replies::RepliesArgs),
    /// Aggregate reported worker tokens addressed to this enrolled gateway.
    RecordedUsage {
        #[arg(long)]
        owner: PublicKey,
    },
    /// Verify pilot thread access or publish a replayable Lific receipt.
    Intake(intake::IntakeArgs),
    /// Look up the verified authors of thread messages for speaker labels.
    Speakers(speakers::SpeakersArgs),
    /// Pause or resume every agent in a thread, as a person (no agent key).
    ThreadControl(thread_control::ThreadControlArgs),
    /// List the owner's active team channels and locally confirmed deployments.
    Onboarding {
        #[arg(long, env = "BUZZ_MANAGER_PUBKEY", hide_env_values = true)]
        manager: PublicKey,
        /// Check this gateway's current relay admission and owner delegation.
        #[arg(long)]
        gateway: Option<nostr::PublicKey>,
    },
    /// Read, save, or apply settings using this host's retained agent signer.
    AgentSettings {
        #[arg(long, env = "BUZZ_MANAGER_PUBKEY", hide_env_values = true)]
        manager: String,
        #[arg(long)]
        agent: PublicKey,
        #[arg(value_parser = ["show", "save", "prepare", "apply"])]
        action: String,
        #[arg(long)]
        revision: Option<u64>,
    },
    /// List, read or apply the narrow settings of existing registered agents as their owner.
    RegisteredSettings {
        #[arg(long, env = "BUZZ_MANAGER_PUBKEY", hide_env_values = true)]
        manager: String,
        /// The registered agent; required by `show` and `apply`.
        #[arg(long, required_if_eq_any = [("action", "show"), ("action", "apply")])]
        agent: Option<PublicKey>,
        #[arg(value_parser = ["list", "show", "apply"])]
        action: String,
    },
    /// List, connect, rename or revoke work accounts, store or clear the
    /// subscription token the hosted Paseo assistant uses for one
    /// (`set-token`, from stdin only), authorize that saved token for Codex workers
    /// (`enable-codex`, revision and account on stdin), read the agent roster's
    /// account view (`roster`), read or assign a
    /// worker's ordered account list, preview and set automatic routing
    /// (`routing`, `set-default`, `set-mode`), and open, check or close a
    /// hosted Claude account's sign-in runner, as the direct owner.
    WorkAccounts {
        #[arg(long, env = "BUZZ_MANAGER_PUBKEY", hide_env_values = true)]
        manager: String,
        /// The registered agent; required by `show`, `assign`, `set-mode` and `set-level`.
        #[arg(long, required_if_eq_any = [("action", "show"), ("action", "assign"),
            ("action", "set-mode"), ("action", "set-level")])]
        agent: Option<PublicKey>,
        #[arg(value_parser = ["list", "roster", "connect", "rename", "revoke", "discard", "pool",
            "set-token", "enable-codex", "set-model-policy", "set-level", "set-credentials",
            "show", "assign", "routing", "set-default", "set-mode", "signin", "signin-status",
            "signin-code", "signin-cancel", "renew", "enroll-gemini"])]
        action: String,
        /// Account ID to enroll with native Google sign-in.
        #[arg(long, required_if_eq("action", "enroll-gemini"))]
        account: Option<String>,
        /// Current account store revision, from work-accounts list.
        #[arg(long, required_if_eq("action", "enroll-gemini"))]
        revision: Option<String>,
    },
    /// Run a dedicated device sign-in for the trusted native plugin.
    Login {
        /// Return the private dedicated cache only to a trusted local pipe.
        #[arg(long, required = true)]
        credential_stdout: bool,
        #[arg(long, env = "BUZZ_MANAGER_PUBKEY", hide_env_values = true)]
        manager: String,
    },
    /// Print the public key of the owner key in BUZZ_PRIVATE_KEY as JSON.
    ///
    /// Runs locally and contacts nothing. Ghost Kitchen Setup uses it so that key
    /// derivation runs in this binary's secp256k1, not in the plugin.
    Identity,
    /// Read owner-safe account credential presence, without pairing or secret values.
    Profile {
        #[arg(long, env = "BUZZ_MANAGER_PUBKEY", hide_env_values = true)]
        manager: String,
    },
    /// Manage owner-signed, channel-bound Paseo workspaces.
    Workspace {
        #[command(subcommand)]
        command: workspace_commands::WorkspaceCmd,
    },
    /// Send or read encrypted workspace approval requests.
    WorkspaceRequest {
        #[command(subcommand)]
        command: workspace_requests::WorkspaceRequestCmd,
    },
    /// Create a channel you own, or show and change a channel's name,
    /// description and archive state.
    Channel {
        #[command(subcommand)]
        command: channel_create::ChannelCmd,
    },
    /// List your agents, add one on its own, or archive and unarchive one.
    Agent {
        #[command(subcommand)]
        command: agent::AgentCmd,
    },
    /// Show or set which of your agents are in your channels and shared there.
    ChannelAgents {
        #[command(subcommand)]
        command: channel_agents::ChannelAgentsCmd,
    },
    /// Record that one of your owner's agents stays private in a channel, for
    /// the owner's personal host to apply. Writes only while the relay
    /// advertises sharing-choice; otherwise nothing is written.
    SharingChoice(sharing_choice::ChooseArgs),
    /// Print this gateway key's live grant from OWNER and the hosted channel
    /// permissions it holds, as JSON.
    Delegation {
        #[arg(long)]
        owner: nostr::PublicKey,
    },
    /// Show who is in your channels; add, promote, demote or remove people.
    ChannelMembers {
        #[command(subcommand)]
        command: channel_members::ChannelMembersCmd,
    },
    /// Show a Paseo pairing QR code and link; secrets go only to an interactive stderr
    Pairing {
        #[arg(long, env = "BUZZ_MANAGER_PUBKEY", hide_env_values = true)]
        manager: String,
        /// Write the secret pairing link to stdout for a trusted local caller.
        #[arg(long)]
        link_stdout: bool,
        /// Write the secret pairing link and its QR code modules as JSON to
        /// stdout for a trusted local caller that draws the code itself.
        #[arg(long, conflicts_with = "link_stdout")]
        link_json: bool,
        /// Refuse a rotated or unadmitted gateway before releasing the pairing link.
        #[arg(long)]
        expected_gateway: Option<PublicKey>,
    },
    /// Renew the enrolled gateway from this host's retained owner grant.
    RenewGateway {
        #[arg(long, env = "BUZZ_MANAGER_PUBKEY", hide_env_values = true)]
        manager: String,
    },
    /// Set up your Paseo daemon: profile, daemon, access grant, and pairing.
    ///
    /// Run it once to onboard; it asks only for what is missing and explains
    /// where to get each value. Run it again to renew the daemon's 90-day
    /// grant and show the pairing again, or with --update to replace stored
    /// credentials.
    Setup {
        /// The Sandbox manager's public key (hex)
        #[arg(long, env = "BUZZ_MANAGER_PUBKEY", hide_env_values = true)]
        manager: String,
        /// Your developer ID (the Terraform `developers` key), when the
        /// manager does not report it
        #[arg(long)]
        developer: Option<String>,
        /// A via profile file to enroll instead of the shared one
        #[arg(long, value_name = "FILE")]
        via_profile: Option<std::path::PathBuf>,
        /// Replace stored credentials; Enter keeps each one
        #[arg(long)]
        update: bool,
        /// Create a new signing key for your agents and add it to GitHub
        #[arg(long)]
        replace_signing_key: bool,
        /// Read setup fields as a JSON object from stdin and omit terminal pairing output.
        #[arg(long, conflicts_with = "team")]
        input_stdin: bool,
        /// Retain the exact signed grant on this personal host for guarded renewal.
        #[arg(long)]
        retain_gateway_renewal: bool,
        /// Treat structured via fields as inline TOML rather than legacy file paths.
        #[arg(long, requires = "input_stdin")]
        inline_via: bool,
        /// Apply a pending permission choice only to this gateway.
        #[arg(long)]
        expected_gateway: Option<PublicKey>,
        /// Owner action the daemon's grant delegates: channel-create,
        /// channel-members or channel-admins; repeatable. `none` delegates
        /// none. Without it the new grant keeps the current grant's.
        #[arg(long = "gateway-permission", value_name = "PERMISSION")]
        gateway_permissions: Vec<crate::commands::gateway::PermissionArg>,
        /// Check gateway admission without adding it to any workspace channels.
        #[arg(long, conflicts_with_all = ["exclude", "team"])]
        skip_channel_sharing: bool,
        /// A workspace channel name or UUID to skip adding your daemon to; repeatable
        #[arg(long = "exclude", value_name = "CHANNEL")]
        exclude: Vec<String>,
        /// Also create the personas of this team snapshot as remote agents
        /// (a `buzz-team-snapshot` export, such as `asgard.team.json`)
        #[arg(long, value_name = "FILE")]
        team: Option<std::path::PathBuf>,
        /// Join only the new team channel. By default each new worker also joins your active stream and forum channels.
        #[arg(requires = "team", long)]
        first_channel_only: bool,
        /// Keep new agents private in every channel they join.
        #[arg(requires = "team", long)]
        keep_private: bool,
        /// Prefix imported team and member names with HANDLE and a hyphen
        #[arg(long, requires = "team", value_name = "HANDLE", value_parser = team::name_prefix)]
        name_prefix: Option<String>,
    },
    /// Create a team snapshot's personas as remote agents in a private team channel.
    ///
    /// Each agent gets its own key, profile and listing, joins the team
    /// channel, and is started once there so later mentions launch it.
    /// Rerunning resumes; it never creates a second identity for a member.
    ImportTeam {
        /// Confirm an older journal belongs to this manager after operator reconciliation.
        #[arg(long)]
        adopt_journal_manager: bool,
        /// A `buzz-team-snapshot` export, such as `asgard.team.json`. Use - for stdin.
        file: std::path::PathBuf,
        /// Join only the new team channel. By default each new worker also joins your active stream and forum channels.
        #[arg(long)]
        first_channel_only: bool,
        /// Keep new agents private in every channel they join.
        #[arg(long)]
        keep_private: bool,
        /// Prefix team and member names with HANDLE and a hyphen. Reuse it on retries.
        #[arg(long, value_name = "HANDLE", value_parser = team::name_prefix)]
        name_prefix: Option<String>,
        /// The Sandbox manager's public key (hex)
        #[arg(long, env = "BUZZ_MANAGER_PUBKEY", hide_env_values = true)]
        manager: String,
        /// The team channel's name (default: the team's name)
        #[arg(long)]
        channel: Option<String>,
        /// The model for every agent (default: each harness's default)
        #[arg(long)]
        model: Option<String>,
    },
}

#[derive(serde::Deserialize)]
struct DispatchAck {
    accepted: bool,
    event_id: String,
    message: String,
}

#[derive(serde::Serialize)]
struct DispatchDecision {
    request: DispatchRequest,
    caller: PublicKey,
    result: DispatchResult,
}

impl DispatchDecision {
    fn from_ack(event: &nostr::Event, request: DispatchRequest, raw: &str) -> Option<Self> {
        let ack: DispatchAck = serde_json::from_str(raw).ok()?;
        if !ack.accepted || ack.event_id != event.id.to_hex() {
            return None;
        }
        let result = serde_json::from_str(&ack.message).ok()?;
        request.accepts(&result).then_some(Self {
            request,
            caller: event.pubkey,
            result,
        })
    }
}

pub(crate) async fn dispatch(command: PaseoCmd, client: &BuzzClient) -> Result<(), CliError> {
    if client.auth_tag_owner_hex().is_some()
        && !matches!(
            command,
            PaseoCmd::Workspace { .. }
                | PaseoCmd::Inbox(..)
                | PaseoCmd::Replies(..)
                | PaseoCmd::Speakers(..)
        )
    {
        let error =
            CliError::Auth("Paseo pairing and setup require the owner's direct signing key".into());
        return Err(match command {
            PaseoCmd::Agent {
                command: agent::AgentCmd::Add { .. },
            } => error.before_agent_write(crate::error::AddRefusal::OwnerKeyRequired),
            PaseoCmd::Channel {
                command: channel_create::ChannelCmd::Create { check: false, .. },
            } => error.channel_create(crate::error::ChannelCreateFailure::Refused(
                crate::error::ChannelRefusal::OwnerKeyRequired,
            )),
            _ => error,
        });
    }
    match command {
        PaseoCmd::OrderUp { request } => {
            let invalid = || CliError::Other("invalid dispatch decision".into());
            let body: DispatchRequest = serde_json::from_str(&request).map_err(|_| invalid())?;
            let event = client.sign_event(body.builder().map_err(|_| invalid())?)?;
            let raw = client
                .post_json_once_authed("/events", &json!(event))
                .await?;
            let decision = DispatchDecision::from_ack(&event, body, &raw).ok_or_else(invalid)?;
            println!(
                "{}",
                serde_json::to_string(&decision).map_err(|_| invalid())?
            );
            Ok(())
        }

        PaseoCmd::RegisteredSettings {
            manager,
            agent,
            action,
        } => {
            let action = registered_settings::AgentConfigAction::parse(&action, agent)?;
            let manager = Manager::new(client, &manager)?;
            registered_settings::run(&manager, action).await
        }
        PaseoCmd::WorkAccounts {
            manager,
            agent,
            action,
            account,
            revision,
        } => {
            let manager = Manager::new(client, &manager)?;
            match (action.as_str(), agent, account, revision) {
                ("enroll-gemini", None, Some(account), Some(revision)) => {
                    work_accounts::enroll_gemini(&manager, &account, &revision).await
                }
                ("enroll-gemini", _, _, _) | (_, _, Some(_), _) | (_, _, _, Some(_)) => {
                    Err(CliError::Usage(
                        "enroll-gemini takes --account and --revision, with no --agent".into(),
                    ))
                }
                (_, agent, None, None) => work_accounts::run(&manager, agent, &action).await,
            }
        }
        PaseoCmd::RenewGateway { manager } => {
            let manager = Manager::new(client, &manager)?;
            renewal::check(client, &manager).await
        }
        PaseoCmd::AgentSettings {
            manager,
            agent,
            action,
            revision,
        } => {
            let input = if action == "save" {
                read_stdin(MAX_SETUP_INPUT_BYTES)?
            } else {
                Zeroizing::new(String::new())
            };
            let action = team::agent_settings::AgentSettingsAction::parse(
                &action,
                input.as_str().to_owned(),
                revision,
            )?;
            let manager = Manager::new(client, &manager)?;
            let report =
                team::agent_settings::run(client, &manager, &team_journal_dir()?, &agent, action)
                    .await?;
            println!("{report}");
            Ok(())
        }
        PaseoCmd::Login {
            credential_stdout: _,
            manager,
        } => {
            if std::io::stdout().is_terminal()
                || !device_login::allowed_target(client.relay_url(), &manager)
            {
                return Err(CliError::Usage("device sign-in requires a trusted plugin pipe and the approved staging manager/relay".into()));
            }
            let executable = std::env::var_os("BUZZ_SETUP_CODEX_EXECUTABLE").ok_or_else(|| {
                CliError::Usage(
                    "use the matching Ghost Kitchen Setup bundle for device sign-in".into(),
                )
            })?;
            let home = std::env::var_os("BUZZ_SETUP_CODEX_HOME").ok_or_else(|| {
                CliError::Usage("a dedicated plugin sign-in directory is required".into())
            })?;
            let cache = device_login::run(
                std::path::Path::new(&executable),
                std::path::Path::new(&home),
            )
            .await?;
            println!("{}", cache.as_str());
            Ok(())
        }

        PaseoCmd::Identity => {
            println!("{}", identity_json(client.keys()));
            Ok(())
        }

        PaseoCmd::Profile { manager } => {
            let manager = Manager::new(client, &manager)?;
            let response = manager.call(Op::Profile, json!({}), PROFILE_BUDGET).await?;
            println!("{}", profile::presence(&response)?);
            Ok(())
        }

        PaseoCmd::Onboarding { gateway, manager } => {
            channels::onboarding(client, gateway, manager).await
        }
        PaseoCmd::Inbox(args) => inbox::dispatch(args, client).await,
        PaseoCmd::Replies(args) => replies::dispatch(args, client).await,
        PaseoCmd::RecordedUsage { owner } => recorded_usage::show(client, owner).await,
        PaseoCmd::Intake(args) => intake::dispatch(args, client).await,
        PaseoCmd::Speakers(args) => speakers::dispatch(args, client).await,
        PaseoCmd::ThreadControl(args) => thread_control::dispatch(args, client).await,
        PaseoCmd::Workspace { command } => workspace_commands::dispatch(command, client).await,
        PaseoCmd::WorkspaceRequest { command } => {
            workspace_requests::dispatch(command, client).await
        }
        PaseoCmd::Channel { command } => channel_create::dispatch(command, client).await,
        PaseoCmd::Agent { command } => agent::dispatch(command, client).await,
        PaseoCmd::ChannelAgents { command } => channel_agents::dispatch(command, client).await,
        PaseoCmd::SharingChoice(args) => {
            let report = sharing_choice::choose_private(client, args).await?;
            println!("{report}");
            Ok(())
        }
        PaseoCmd::ChannelMembers { command } => channel_members::dispatch(command, client).await,
        PaseoCmd::LinkedRead {
            owner,
            channel,
            request,
        } => {
            let body = json!({"owner": owner, "channel": channel, "request": request});
            let raw = client
                .post_json_authed("/channels/delegated-access", &body)
                .await?;
            let response: Value = serde_json::from_str(&raw)
                .map_err(|_| CliError::Other("invalid linked read response".into()))?;
            let expected = json!({"owner": owner, "channel": channel, "request": request,
                "gateway": client.keys().public_key(), "allowed": true});
            if response != expected {
                return Err(CliError::Auth("linked read unavailable".into()));
            }
            println!("{expected}");
            Ok(())
        }
        PaseoCmd::Delegation { owner } => delegated::status(client, owner).await,
        PaseoCmd::Pairing {
            manager,
            link_stdout,
            link_json,
            expected_gateway,
        } => {
            if !link_stdout && !link_json {
                require_terminal()?;
            }
            let manager = Manager::new(client, &manager)?;
            let (public, secret) =
                profile_pairing(&manager.call(Op::Profile, json!({}), PROFILE_BUDGET).await?)?;
            if let Some(expected) = expected_gateway {
                verify_pairing_gateway(&public, expected)?;
                if !channels::admitted(client, &expected.to_hex()).await?
                    || !workspace_membership::active_gateways(client, client.keys().public_key())
                        .await?
                        .contains(&expected)
                {
                    return Err(CliError::Auth(
                        "pairing gateway is not currently admitted and delegated".into(),
                    ));
                }
            }
            if link_stdout {
                println!("{}", secret.link.as_str());
            } else if link_json {
                println!("{}", pairing_json(&secret)?.as_str());
            } else {
                print_pairing(&secret);
                println!("{public}");
            }
            Ok(())
        }
        PaseoCmd::ImportTeam {
            adopt_journal_manager,
            file,
            name_prefix,
            first_channel_only,
            keep_private,
            manager,
            channel,
            model,
        } => {
            let team = if file.as_os_str() == "-" {
                team::parse_snapshot(&read_stdin(MAX_SNAPSHOT_BYTES)?, name_prefix.as_deref())?
            } else {
                read_team(&file, name_prefix.as_deref())?
            };
            let manager = Manager::new(client, &manager)?;
            let mut options = team_options(channel, model, first_channel_only, keep_private)?;
            options.adopt_journal_manager = adopt_journal_manager;
            let report = team::import(client, &manager, &team, options).await?;
            println!("{report}");
            team::outcome(&report)
        }
        PaseoCmd::Setup {
            manager,
            developer,
            via_profile,
            update,
            replace_signing_key,
            input_stdin,
            retain_gateway_renewal,
            inline_via,
            skip_channel_sharing,
            exclude,
            team,
            name_prefix,
            first_channel_only,
            keep_private,
            expected_gateway,
            gateway_permissions,
        } => {
            let gateway_permissions =
                crate::commands::gateway::chosen_permissions(&gateway_permissions)?;
            // Read the snapshot before any prompt, so a bad path fails first.
            let team = team
                .as_deref()
                .map(|file| read_team(file, name_prefix.as_deref()))
                .transpose()?;
            let mut terminal = profile::Terminal;
            let mut inputs = if input_stdin {
                let text = read_stdin(MAX_SETUP_INPUT_BYTES)?;
                Some(profile::Inputs::parse_shape(&text, inline_via)?)
            } else {
                require_terminal()?;
                if !std::io::stdin().is_terminal() {
                    return Err(CliError::Usage(
                        "setup asks questions; run it from an interactive terminal".into(),
                    ));
                }
                None
            };
            let manager = Manager::new(client, &manager)?;
            let described = setup::prepare(&manager, inputs.as_mut(), inline_via).await?;
            let prompt: &mut dyn profile::Prompt = match inputs.as_mut() {
                Some(inputs) => inputs,
                None => &mut terminal,
            };
            let via_profile = via_profile
                .or_else(|| prompt.via_profile_path().map(std::path::PathBuf::from))
                .map(|path| read_bounded(&path, MAX_VIA_PROFILE_BYTES))
                .transpose()?;
            let options = setup::Options {
                developer,
                local: profile::Local::collect(via_profile, prompt),
                update,
                github_api: "https://api.github.com".into(),
                keygen: profile::generate_signing_key,
                add_key: profile::add_signing_key,
                exclude: exclude.clone(),
                skip_channel_sharing,
                pending_channel: team.as_ref().map(|team| team.name.clone()),
                renewal_journal: retain_gateway_renewal
                    .then(renewal::Journal::open)
                    .transpose()?,
                replace_signing_key,
                expected_gateway,
                gateway_permissions,
            };
            let outcome =
                setup::run_with_profile(client, &manager, prompt, options, described).await?;
            dispatch_setup(
                outcome,
                |report| println!("{report}"),
                async |outcome| {
                    // Pairing first: a failed agent start must not hide it.
                    if !input_stdin {
                        setup::show_pairing(outcome);
                    }
                    let mut team_result = Ok(());
                    if let Some(team) = team {
                        eprintln!(
                    "Creating the {} agents; each starts once, which can take a few minutes.",
                    team.name
                );
                        match team::import(
                            client,
                            &manager,
                            &team,
                            team_options(None, None, first_channel_only, keep_private)?,
                        )
                        .await
                        {
                            Ok(report) => {
                                team_result = team::outcome(&report);
                                outcome.report["team"] = report;
                                // The team channel did not exist when setup shared
                                // channels; refresh in case it now has a workspace.
                                if let Some(gateway) = outcome.report["gateway_pubkey"]
                                    .as_str()
                                    .and_then(|key| PublicKey::from_hex(key).ok())
                                {
                                    outcome.report["channels"] =
                                        channels::share(client, gateway, &exclude, None).await?;
                                }
                            }
                            Err(error) => team_result = Err(error),
                        }
                    }
                    team_result
                },
            )
            .await
        }
    }
}

/// Snapshots embed avatars; Asgard's seven are about 2 MB.
const MAX_SNAPSHOT_BYTES: u64 = 64 * 1024 * 1024;
/// The manager stores the whole profile in 64 KiB.
const MAX_VIA_PROFILE_BYTES: u64 = 64 * 1024;
const MAX_SETUP_INPUT_BYTES: u64 = 64 * 1024;

fn read_stdin(max: u64) -> Result<Zeroizing<String>, CliError> {
    let mut text = Zeroizing::new(String::new());
    std::io::stdin()
        .lock()
        .take(max + 1)
        .read_to_string(&mut text)
        .map_err(|_| CliError::Usage("could not read UTF-8 input from stdin".into()))?;
    if text.len() as u64 > max {
        return Err(CliError::Usage(format!("stdin is larger than {max} bytes")));
    }
    Ok(text)
}

fn read_team(path: &std::path::Path, prefix: Option<&str>) -> Result<team::Team, CliError> {
    team::parse_snapshot(&read_bounded(path, MAX_SNAPSHOT_BYTES)?, prefix)
}

/// Read at most `max` bytes of UTF-8, refusing larger input (or a device
/// that never ends) instead of exhausting memory.
fn read_bounded(path: &std::path::Path, max: u64) -> Result<String, CliError> {
    use std::io::Read;
    let failed = |error: std::io::Error| {
        CliError::Usage(format!("could not read {}: {error}", path.display()))
    };
    let file = std::fs::File::open(path).map_err(failed)?;
    let mut text = String::new();
    file.take(max + 1)
        .read_to_string(&mut text)
        .map_err(failed)?;
    if text.len() as u64 > max {
        return Err(CliError::Usage(format!(
            "{} is larger than {max} bytes",
            path.display()
        )));
    }
    Ok(text)
}

fn team_options(
    channel: Option<String>,
    model: Option<String>,
    first_channel_only: bool,
    keep_private: bool,
) -> Result<team::Options, CliError> {
    Ok(team::Options {
        first_channel_only,
        keep_private,
        channel,
        model,
        journal_dir: team_journal_dir()?,
        adopt_journal_manager: false,
        existing_channel: None,
    })
}

fn team_journal_dir() -> Result<std::path::PathBuf, CliError> {
    dirs::config_dir()
        .map(|path| path.join("buzz").join("paseo-teams"))
        .ok_or_else(|| CliError::Other("no configuration directory for the team journal".into()))
}

const PROFILE_BUDGET: Duration = Duration::from_secs(15);
/// `enroll` checks the GitHub token and writes two secrets before it answers.
const ENROLL_BUDGET: Duration = Duration::from_secs(90);

fn require_terminal() -> Result<(), CliError> {
    if std::io::stderr().is_terminal() {
        return Ok(());
    }
    Err(CliError::Usage("pairing requires interactive stderr; its password is never written to JSON or redirected output".into()))
}

fn print_password(password: &str) {
    eprintln!("Paseo pairing password (private; interactive stderr only): {password}");
}

/// The owner's encrypted request channel to one Sandbox manager.
pub(super) struct Manager {
    relay: String,
    owner: Keys,
    manager: PublicKey,
}

impl Manager {
    fn new(client: &BuzzClient, manager: &str) -> Result<Self, CliError> {
        let manager = PublicKey::from_hex(manager)
            .map_err(|_| CliError::Usage("invalid manager public key".into()))?;
        let relay = client.relay_url().replacen("https://", "wss://", 1);
        if !relay.starts_with("wss://") {
            return Err(CliError::Usage(format!(
                "pairing requires a WSS relay, but the relay is {relay}; set BUZZ_RELAY_URL to your relay's wss:// or https:// URL"
            )));
        }
        Ok(Self {
            relay,
            owner: client.keys().clone(),
            manager,
        })
    }

    /// Send one owner-signed operation and return the manager's response.
    /// A refusal (`ok: false`) is returned as an error naming its code.
    pub(super) async fn call(
        &self,
        op: Op,
        payload: Value,
        budget: Duration,
    ) -> Result<Value, CliError> {
        let request = Request::new(op, uuid::Uuid::new_v4().to_string(), payload);
        refusal(
            op,
            call(
                &self.relay,
                &self.owner,
                None,
                self.manager,
                request,
                budget,
            )
            .await?,
        )
    }

    /// Send one operation signed as an owned agent, admitted through its
    /// NIP-OA `auth_tag`, as the relay provider does for `deploy`.
    pub(super) async fn call_as(
        &self,
        agent: &Keys,
        auth_tag: &str,
        op: Op,
        request_id: &str,
        payload: Value,
        budget: Duration,
    ) -> Result<Value, CliError> {
        let request = Request::new(op, request_id.to_owned(), payload);
        refusal(
            op,
            call(
                &self.relay,
                agent,
                Some(auth_tag),
                self.manager,
                request,
                budget,
            )
            .await?,
        )
    }

    /// Send one typed `Op::AgentConfig` request and return the manager's
    /// success payload.
    pub(super) async fn call_typed_agent_config(
        &self,
        request: &buzz_session_control::AgentConfigRequest,
    ) -> Result<Value, CliError> {
        let payload = serde_json::to_value(request).map_err(|_| unavailable())?;
        self.call(Op::AgentConfig, payload, PROFILE_BUDGET).await
    }

    pub(super) fn relay(&self) -> &str {
        &self.relay
    }
}

/// The manager's response, or its refusal (`ok: false`) as an error naming
/// the code.
fn refusal(op: Op, response: Value) -> Result<Value, CliError> {
    use crate::error::WorkAccountFailure;

    let (failure, message) = match ReplyStatus::from_value(&response) {
        Some(ReplyStatus::Ok) => return Ok(response),
        Some(ReplyStatus::Refused(ManagerError::Indeterminate(_))) => (
            WorkAccountFailure::Indeterminate,
            "The profile write could not be confirmed. Check profile status before retrying".into(),
        ),
        Some(ReplyStatus::Refused(ManagerError::Refused(refused))) => {
            let detail = if refused.error.is_empty() {
                "unknown"
            } else {
                &refused.error
            };
            let message = format!("{REFUSED} ({}): {detail}", refused.code);
            (WorkAccountFailure::Refused(refused.code), message)
        }
        Some(ReplyStatus::UncodedError { error }) => {
            let detail = if error.is_empty() { "unknown" } else { &error };
            (
                WorkAccountFailure::Uncoded,
                format!("{REFUSED} (unknown): {detail}"),
            )
        }
        None => (
            WorkAccountFailure::InvalidReply,
            format!("{REFUSED} (unknown): unknown"),
        ),
    };
    Err(if op == Op::WorkAccounts {
        CliError::WorkAccount { failure, message }
    } else {
        CliError::Other(message)
    })
}

/// How a definite manager refusal begins, unlike an ambiguous lost reply.
const REFUSED: &str = "the Sandbox manager refused the request";

fn unavailable() -> CliError {
    CliError::Other(
        "Paseo pairing unavailable; check manager, enrollment and relay, then retry".into(),
    )
}

async fn call(
    relay: &str,
    owner: &Keys,
    auth_tag: Option<&str>,
    manager: PublicKey,
    request: Request,
    budget: Duration,
) -> Result<Value, CliError> {
    tokio::time::timeout(budget, async {
        let event = build_request(owner, &manager, auth_tag, &request, Timestamp::now()).map_err(|_| unavailable())?;
        let tag = auth_tag.map(buzz_sdk::nip_oa::parse_auth_tag).transpose().map_err(|_| unavailable())?;
        let mut ws = NostrWsConnection::connect_authenticated(relay, owner, tag.as_ref()).await.map_err(|_| unavailable())?;
        ws.send_raw(&json!(["REQ","paseo-pairing",{"kinds":[KIND],"authors":[manager],"#p":[owner.public_key()],"#e":[event.id],"limit":0}])).await.map_err(|_| unavailable())?;
        let (mut sent, mut accepted, mut done) = (false, false, None);
        for _ in 0..64 {
            match ws.next_event(budget).await.map_err(|_| unavailable())? {
                RelayMessage::Eose { subscription_id } if subscription_id == "paseo-pairing" && !sent => {
                    ws.send_raw(&json!(["EVENT",event])).await.map_err(|_| unavailable())?;
                    sent = true;
                }
                RelayMessage::Ok(ok) if sent && ok.event_id == event.id.to_hex() => {
                    if !ok.accepted { return Err(unavailable()); }
                    accepted = true;
                }
                RelayMessage::Event { subscription_id, event: reply } if sent && subscription_id == "paseo-pairing" => {
                    if reply.content.len() > 100_000 { continue; }
                    let Ok(opened) = open_reply(&reply, owner, &manager, &event.id) else { continue };
                    if opened.request_id != request.request_id { continue; }
                    let now = Timestamp::now();
                    if buzz_session_control::check_created_at(reply.created_at, now).is_err()
                        || !reply.tags.iter().any(|tag| matches!(tag.as_slice(), [name, expiry] if name == "expiration" && expiry.parse::<u64>().is_ok_and(|expiry| expiry > now.as_secs()))) {
                        continue;
                    }
                    if opened.status == Status::Done { done = Some(opened.response.ok_or_else(unavailable)?); }
                }
                RelayMessage::Closed { .. } | RelayMessage::Auth { .. } => return Err(unavailable()),
                _ => {}
            }
            if accepted && done.is_some() { return done.ok_or_else(unavailable); }
        }
        Err(unavailable())
    }).await.map_err(|_| unavailable())?
}

/// Whether `command` is `paseo identity`, which runs before relay setup.
pub(crate) fn is_identity(command: &PaseoCmd) -> bool {
    matches!(command, PaseoCmd::Identity)
}

/// `paseo identity` output: the public key only.
pub(crate) fn identity_json(keys: &Keys) -> Value {
    json!({"pubkey": keys.public_key().to_hex()})
}

/// The profile operation's pairing, for the existing test vectors.
#[cfg(test)]
async fn exchange(
    relay: &str,
    owner: &Keys,
    manager: PublicKey,
    budget: Duration,
) -> Result<(Value, Secret), CliError> {
    let request = Request::new(Op::Profile, uuid::Uuid::new_v4().to_string(), json!({}));
    profile_pairing(&call(relay, owner, None, manager, request, budget).await?)
}

fn profile_pairing(response: &Value) -> Result<(Value, Secret), CliError> {
    if response["codex_login_pending"] == true {
        return Err(CliError::Other(
            "Finish ChatGPT setup before pairing.".into(),
        ));
    }
    pairing(response)
}

fn verify_pairing_gateway(public: &Value, expected: PublicKey) -> Result<(), CliError> {
    if public["gateway_pubkey"].as_str() != Some(expected.to_hex().as_str()) {
        return Err(CliError::Auth(
            "pairing gateway changed; run setup and check admission again".into(),
        ));
    }
    Ok(())
}

fn pairing(response: &Value) -> Result<(Value, Secret), CliError> {
    if response["ok"] != true {
        return Err(unavailable());
    }
    let value = &response["paseo"];
    let text = |key| {
        value[key]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 4096 && !s.chars().any(char::is_control))
            .ok_or_else(unavailable)
    };
    let password = text("password")?;
    if !URL_SAFE_NO_PAD
        .decode(password)
        .is_ok_and(|raw| raw.len() == 32)
    {
        return Err(unavailable());
    }
    let gateway = text("gateway_pubkey")?;
    PublicKey::from_hex(gateway).map_err(|_| unavailable())?;
    let link = connect_link(text("offer_url")?, password).ok_or_else(unavailable)?;
    Ok((
        json!({"offer_url":text("offer_url")?,"server_id":text("server_id")?,"gateway_pubkey":gateway}),
        Secret {
            password: Zeroizing::new(password.to_owned()),
            link,
        },
    ))
}

/// The pairing secrets: the daemon password, and a Paseo link that carries it.
struct Secret {
    password: Zeroizing<String>,
    link: Zeroizing<String>,
}

/// The link as a QR code of Unicode half blocks. Light modules are drawn, so
/// the code has the correct polarity on a dark terminal background.
fn qr(link: &str) -> Option<Zeroizing<String>> {
    let code = QrCode::with_error_correction_level(link.as_bytes(), EcLevel::L).ok()?;
    Some(Zeroizing::new(
        code.render::<Dense1x2>()
            .dark_color(Dense1x2::Light)
            .light_color(Dense1x2::Dark)
            .build(),
    ))
}

/// The pairing link with its QR code as rows of `1` (dark) and `0` (light)
/// modules, without a quiet zone, for a trusted local caller that draws the
/// code itself. Error correction M keeps a code shown on a screen scannable.
fn pairing_json(secret: &Secret) -> Result<Zeroizing<String>, CliError> {
    let code = QrCode::with_error_correction_level(secret.link.as_bytes(), EcLevel::M)
        .map_err(|_| unavailable())?;
    let rows = Zeroizing::new(
        code.to_colors()
            .chunks(code.width())
            .map(|row| {
                row.iter()
                    .map(|color| {
                        if *color == qrcode::Color::Dark {
                            '1'
                        } else {
                            '0'
                        }
                    })
                    .collect::<String>()
            })
            .collect::<Vec<_>>(),
    );
    Ok(Zeroizing::new(
        json!({"link": secret.link.as_str(), "qr": rows.as_slice()}).to_string(),
    ))
}

fn print_pairing(secret: &Secret) {
    eprintln!("Paseo pairing (private: anyone with this QR code or link can use your daemon).\nIn the Paseo app, add a host with Scan QR, or paste the link.");
    if let Some(code) = qr(&secret.link) {
        eprintln!("{}", code.as_str());
    }
    eprintln!("Link: {}", secret.link.as_str());
    print_password(&secret.password);
}

/// The offer as Paseo's `#connect=` link, which also carries the password, so
/// a Paseo app pairs from one QR scan, pasted link, or opened link. The
/// fragment is a URI-encoded `relay://<endpoint>/<server id>?key=…&ssl=true&password=…`.
fn connect_link(offer_url: &str, password: &str) -> Option<Zeroizing<String>> {
    let (base, payload) = offer_url.split_once("/#offer=")?;
    let offer: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    let endpoint = offer["relay"]["endpoint"].as_str()?;
    let server = offer["serverId"].as_str().filter(|id| !id.is_empty())?;
    let key = offer["daemonPublicKeyB64"]
        .as_str()
        .filter(|key| !key.is_empty())?;
    let endpoint_ok = endpoint.rsplit_once(':').is_some_and(|(host, port)| {
        !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
            && port.parse::<u16>().is_ok_and(|port| port != 0)
    });
    if !base.starts_with("https://")
        || offer["v"] != 2
        || offer["relay"]["useTls"] != true
        || !endpoint_ok
    {
        return None;
    }
    let encode =
        |text: &str| url::form_urlencoded::byte_serialize(text.as_bytes()).collect::<String>();
    let relay = Zeroizing::new(format!(
        "relay://{endpoint}/{}?key={}&ssl=true&password={}",
        encode(server),
        encode(key),
        encode(password)
    ));
    Some(Zeroizing::new(format!(
        "{base}/#connect={}",
        encode(&relay)
    )))
}

mod agent;
mod channel_agents;
mod channel_create;
mod channel_invite;
mod channel_members;
mod channel_settings;
mod channels;
mod delegated;
mod device_login;
mod gemini_login;
mod inbox;
mod intake;
mod profile;
mod recorded_usage;
mod registered_settings;
mod renewal;
mod replies;
mod setup;
mod sharing_choice;
pub(crate) mod speakers;
mod team;
#[cfg(test)]
mod test_prompt;
mod thread_control;
#[cfg(test)]
mod work_account_error_tests;
mod work_accounts;
mod workspace_commands;
mod workspace_membership;
pub(crate) use workspace_membership::posting_member;
pub(crate) mod shared_workspaces;
mod workspace_requests;
pub(crate) mod workspaces;

/// A pending gateway or login still needs the public signing-key handoff on stdout.
/// Never offer pairing or start agents before the gateway is ready.
async fn dispatch_setup(
    mut outcome: setup::Outcome,
    emit: impl FnOnce(&Value),
    pair_and_import: impl AsyncFnOnce(&mut setup::Outcome) -> Result<(), CliError>,
) -> Result<(), CliError> {
    let result = if outcome.report["gateway_pending"] == true
        || outcome.report["codex_login_pending"] == true
    {
        Ok(())
    } else {
        pair_and_import(&mut outcome).await
    };
    emit(&outcome.report);
    setup::outcome(&outcome.report).and(result)
}

#[cfg(test)]
mod tests;
