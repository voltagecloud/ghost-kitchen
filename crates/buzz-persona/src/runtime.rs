//! Shared agent runtime identities, aliases, and per-runtime capabilities.
//!
//! Each known runtime is modeled as its own zero-sized struct wrapped in
//! [`AgentRuntime`], with [`UnknownRuntime`] carrying unrecognized identities.
//! Callers parse a raw spawn command once via [`AgentCommand`] or
//! [`AgentRuntime::from_command`], an exact persona `runtime:` id via
//! [`AgentRuntime::from_persona_runtime_id`], or an adapter's reported
//! `initialize` package name via [`AgentRuntime::from_reported_name`] and query
//! typed capabilities instead of matching command strings across crates.

use std::fmt;

use crate::persona::ModelRef;

/// Default CLI output format applied to every agent subprocess so `buzz` reads
/// drop signature material unless the operator or persona overrides it.
pub const AGENT_OUTPUT_FORMAT_ENV: (&str, &str) = ("BUZZ_OUTPUT_FORMAT", "agent");

/// Binary and reported adapter name used by Buzz's Pi ACP fork.
pub const PI_ACP_NAME: &str = "buzz-pi-acp";

/// Package name reported by `claude-agent-acp` in its `initialize` response.
///
/// Any adapter reporting this name supports `_meta.systemPrompt: {append: ...}`
/// on `session/new`.
pub const CLAUDE_AGENT_ACP_PACKAGE: &str = "@agentclientprotocol/claude-agent-acp";

const BASE_ENV: &[(&str, &str)] = &[AGENT_OUTPUT_FORMAT_ENV];

/// Hermes starts every profile-configured MCP server before responding to
/// `initialize` unless skipped; ACP hosts pass session MCP servers explicitly.
const HERMES_ENV: &[(&str, &str)] = &[
    AGENT_OUTPUT_FORMAT_ENV,
    ("HERMES_ACP_SKIP_CONFIGURED_MCP", "1"),
];

const GOOSE_ARGS: &[&str] = &["acp"];

/// Antigravity CLI ACP server args; telemetry stays disabled in hosted Sandboxes.
const AGY_ARGS: &[&str] = &["acp", "--disable-telemetry"];

const NO_ARGS: &[&str] = &[];

/// Ordering used when projecting a provider-qualified [`ModelRef`] into env vars.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelEnvOrder {
    /// Emit `provider` before `model` (Goose convention).
    ProviderFirst,
    /// Emit `model` before `provider` (`buzz-agent` convention).
    ModelFirst,
}

/// Environment variable names and ordering used to project a persona's [`ModelRef`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelEnv {
    /// Environment variable carrying the provider half when present.
    pub provider: &'static str,
    /// Environment variable carrying the model identifier.
    pub model: &'static str,
    /// Emission order when both provider and model are present.
    pub order: ModelEnvOrder,
}

impl ModelEnv {
    /// Project a parsed [`ModelRef`] into `(key, value)` environment pairs,
    /// preserving each runtime's variable order for `buzz pack inspect`.
    pub fn project(&self, model: &ModelRef) -> Vec<(String, String)> {
        let mut vars = Vec::with_capacity(2);
        match self.order {
            ModelEnvOrder::ProviderFirst => {
                if let Some(provider) = model.provider.as_ref() {
                    vars.push((self.provider.to_owned(), provider.as_str().to_owned()));
                }
                vars.push((self.model.to_owned(), model.model.clone()));
            }
            ModelEnvOrder::ModelFirst => {
                vars.push((self.model.to_owned(), model.model.clone()));
                if let Some(provider) = model.provider.as_ref() {
                    vars.push((self.provider.to_owned(), provider.as_str().to_owned()));
                }
            }
        }
        vars
    }
}

const BUZZ_AGENT_MODEL_ENV: ModelEnv = ModelEnv {
    provider: "BUZZ_AGENT_PROVIDER",
    model: "BUZZ_AGENT_MODEL",
    order: ModelEnvOrder::ModelFirst,
};

const GOOSE_MODEL_ENV: ModelEnv = ModelEnv {
    provider: "GOOSE_PROVIDER",
    model: "GOOSE_MODEL",
    order: ModelEnvOrder::ProviderFirst,
};

/// Standard ACP adapter family for usage and capability tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandardAdapter {
    /// Claude Code / `claude-agent-acp` adapter family.
    Claude,
    /// Codex / `codex-acp` adapter family.
    Codex,
}

/// System-prompt transport indicated by an adapter's reported `initialize` name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportedSystemPrompt {
    /// Goose custom system-prompt extension method, probed per process.
    GooseExtension,
    /// Buzz Pi ACP `_meta` system-prompt transport.
    PiMeta,
    /// `claude-agent-acp` `_meta.systemPrompt` transport.
    ClaudeMeta,
    /// Standard ACP protocol v2 `session/new` system-prompt field.
    ProtocolField,
}

/// Goose ACP runtime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GooseRuntime;

/// Claude Code ACP runtime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClaudeRuntime;

/// Codex ACP runtime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CodexRuntime;

/// Antigravity CLI (`agy`) ACP runtime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgyRuntime;

/// Gemini CLI runtime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GeminiRuntime;

/// Ghost Kitchen's built-in `buzz-agent` runtime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuzzAgentRuntime;

/// Hermes ACP runtime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HermesRuntime;

/// Buzz Pi ACP runtime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PiRuntime;

/// Fallback runtime for an unrecognized command, persona runtime id, or
/// reported adapter name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownRuntime {
    identity: String,
}

impl UnknownRuntime {
    /// The normalized command identity, verbatim persona runtime id, or
    /// verbatim reported adapter name.
    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// Default launch arguments (`None` for unrecognized commands).
    pub fn default_args(&self) -> Option<&'static [&'static str]> {
        None
    }

    /// Default environment variables (shared output format only).
    pub fn default_env(&self) -> &'static [(&'static str, &'static str)] {
        BASE_ENV
    }

    /// Standard adapter family (`None` for unrecognized commands).
    pub fn standard_adapter(&self) -> Option<StandardAdapter> {
        None
    }

    /// System-prompt transport (falls back to standard protocol v2 field).
    pub fn reported_system_prompt(&self) -> ReportedSystemPrompt {
        ReportedSystemPrompt::ProtocolField
    }

    /// CLI harness label (`None` for unrecognized commands).
    pub fn harness_label(&self) -> Option<&'static str> {
        None
    }

    /// Whether this runtime requires Codex Seatbelt network env injection.
    pub fn needs_network_env(&self) -> bool {
        false
    }

    /// Whether the client tracks the last assistant message separately.
    pub fn tracks_last_message(&self) -> bool {
        false
    }

    /// Whether the runtime emits Goose `_meta` usage notifications.
    pub fn emits_goose_meta(&self) -> bool {
        false
    }

    /// Whether launch injects Buzz's managed `.agents/skills` argument.
    pub fn injects_managed_skills(&self) -> bool {
        false
    }

    /// Environment variable pair used for persona model projection.
    pub fn model_env(&self) -> ModelEnv {
        GOOSE_MODEL_ENV
    }
}

macro_rules! runtime_table {
    ($( $variant:ident($inner:ident) {
        commands: [$($command:expr),* $(,)?],
        persona_ids: [$($persona_id:expr),* $(,)?],
        reported: [$($reported:expr),* $(,)?],
        args: $args:expr,
        env: $env:expr,
        adapter: $adapter:expr,
        system_prompt: $system_prompt:expr,
        label: $label:expr,
        network_env: $network_env:expr,
        tracks_last_message: $tracks_last_message:expr,
        goose_meta: $goose_meta:expr,
        managed_skills: $managed_skills:expr,
        model_env: $model_env:expr,
    } )*) => {
        /// Typed identity of an ACP agent runtime and its static capabilities.
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum AgentRuntime {
            $(
                #[doc = concat!("See [`", stringify!($inner), "`].")]
                $variant($inner),
            )*
            /// Unrecognized runtime; see [`UnknownRuntime`].
            Unknown(UnknownRuntime),
        }

        $(
            impl $inner {
                /// Normalized command aliases that resolve to this runtime.
                pub const COMMAND_ALIASES: &'static [&'static str] = &[$($command),*];
                /// Exact persona `runtime:` identifiers that resolve to this runtime.
                pub const PERSONA_RUNTIME_IDS: &'static [&'static str] = &[$($persona_id),*];
                /// Exact `initialize` adapter names that resolve to this runtime.
                pub const REPORTED_ALIASES: &'static [&'static str] = &[$($reported),*];

                /// Default launch arguments when no explicit args are configured.
                pub fn default_args(&self) -> Option<&'static [&'static str]> {
                    $args
                }

                /// Default environment variables applied when spawning this runtime.
                pub fn default_env(&self) -> &'static [(&'static str, &'static str)] {
                    $env
                }

                /// Standard adapter family for usage and capability tracking.
                pub fn standard_adapter(&self) -> Option<StandardAdapter> {
                    $adapter
                }

                /// System-prompt transport for an adapter reporting this runtime.
                pub fn reported_system_prompt(&self) -> ReportedSystemPrompt {
                    $system_prompt
                }

                /// CLI-visible harness label (`claude`, `codex`, `gemini`, `buzz-agent`).
                pub fn harness_label(&self) -> Option<&'static str> {
                    $label
                }

                /// Whether this runtime requires Codex Seatbelt network env injection.
                pub fn needs_network_env(&self) -> bool {
                    $network_env
                }

                /// Whether the client tracks the last assistant message separately.
                pub fn tracks_last_message(&self) -> bool {
                    $tracks_last_message
                }

                /// Whether the runtime emits Goose `_meta` usage notifications.
                pub fn emits_goose_meta(&self) -> bool {
                    $goose_meta
                }

                /// Whether launch injects Buzz's managed `.agents/skills` argument.
                pub fn injects_managed_skills(&self) -> bool {
                    $managed_skills
                }

                /// Environment variable pair used for persona model projection.
                pub fn model_env(&self) -> ModelEnv {
                    $model_env
                }
            }
        )*

        impl AgentRuntime {
            /// Parse a raw spawn command (path, case, and Windows shims normalized).
            pub fn from_command(command: &str) -> Self {
                AgentCommand::new(command).into_runtime()
            }

            /// Match an exact persona `runtime:` identifier without executable
            /// normalization (no path stripping, case folding, or shim removal).
            pub fn from_persona_runtime_id(id: &str) -> Self {
                $(
                    if $inner::PERSONA_RUNTIME_IDS.contains(&id) {
                        return Self::$variant($inner);
                    }
                )*
                Self::Unknown(UnknownRuntime {
                    identity: id.to_owned(),
                })
            }

            /// Match an exact adapter name reported in ACP `initialize`.
            pub fn from_reported_name(name: &str) -> Self {
                $(
                    if $inner::REPORTED_ALIASES.contains(&name) {
                        return Self::$variant($inner);
                    }
                )*
                Self::Unknown(UnknownRuntime {
                    identity: name.to_owned(),
                })
            }

            /// Resolve an exact CLI harness label (`claude`, `codex`, `gemini`, `buzz-agent`).
            pub fn from_harness_label(label: &str) -> Option<Self> {
                $(
                    if $inner.harness_label() == Some(label) {
                        return Some(Self::$variant($inner));
                    }
                )*
                None
            }

            fn from_identity(identity: &str) -> Self {
                $(
                    if $inner::COMMAND_ALIASES.contains(&identity) {
                        return Self::$variant($inner);
                    }
                )*
                Self::Unknown(UnknownRuntime {
                    identity: identity.to_owned(),
                })
            }

            /// Canonical command name for known runtimes, or the stored
            /// identity for [`UnknownRuntime`].
            pub fn canonical_name(&self) -> &str {
                match self {
                    $(
                        Self::$variant(_) => $inner::COMMAND_ALIASES
                            .first()
                            .copied()
                            .unwrap_or_default(),
                    )*
                    Self::Unknown(unknown) => unknown.identity(),
                }
            }

            /// Default launch arguments when no explicit args are configured.
            pub fn default_args(&self) -> Option<&'static [&'static str]> {
                match self {
                    $( Self::$variant(inner) => inner.default_args(), )*
                    Self::Unknown(inner) => inner.default_args(),
                }
            }

            /// Default environment variables applied when spawning this runtime.
            pub fn default_env(&self) -> &'static [(&'static str, &'static str)] {
                match self {
                    $( Self::$variant(inner) => inner.default_env(), )*
                    Self::Unknown(inner) => inner.default_env(),
                }
            }

            /// Standard adapter family for usage and capability tracking.
            pub fn standard_adapter(&self) -> Option<StandardAdapter> {
                match self {
                    $( Self::$variant(inner) => inner.standard_adapter(), )*
                    Self::Unknown(inner) => inner.standard_adapter(),
                }
            }

            /// System-prompt transport for an adapter reporting this runtime.
            pub fn reported_system_prompt(&self) -> ReportedSystemPrompt {
                match self {
                    $( Self::$variant(inner) => inner.reported_system_prompt(), )*
                    Self::Unknown(inner) => inner.reported_system_prompt(),
                }
            }

            /// CLI-visible harness label (`claude`, `codex`, `gemini`, `buzz-agent`).
            pub fn harness_label(&self) -> Option<&'static str> {
                match self {
                    $( Self::$variant(inner) => inner.harness_label(), )*
                    Self::Unknown(inner) => inner.harness_label(),
                }
            }

            /// Whether this runtime requires Codex Seatbelt network env injection.
            pub fn needs_network_env(&self) -> bool {
                match self {
                    $( Self::$variant(inner) => inner.needs_network_env(), )*
                    Self::Unknown(inner) => inner.needs_network_env(),
                }
            }

            /// Whether the client tracks the last assistant message separately.
            pub fn tracks_last_message(&self) -> bool {
                match self {
                    $( Self::$variant(inner) => inner.tracks_last_message(), )*
                    Self::Unknown(inner) => inner.tracks_last_message(),
                }
            }

            /// Whether the runtime emits Goose `_meta` usage notifications.
            pub fn emits_goose_meta(&self) -> bool {
                match self {
                    $( Self::$variant(inner) => inner.emits_goose_meta(), )*
                    Self::Unknown(inner) => inner.emits_goose_meta(),
                }
            }

            /// Whether launch injects Buzz's managed `.agents/skills` argument.
            pub fn injects_managed_skills(&self) -> bool {
                match self {
                    $( Self::$variant(inner) => inner.injects_managed_skills(), )*
                    Self::Unknown(inner) => inner.injects_managed_skills(),
                }
            }

            /// Environment variable pair used for persona model projection.
            pub fn model_env(&self) -> ModelEnv {
                match self {
                    $( Self::$variant(inner) => inner.model_env(), )*
                    Self::Unknown(inner) => inner.model_env(),
                }
            }
        }
    };
}

runtime_table! {
    Goose(GooseRuntime) {
        commands: ["goose"],
        persona_ids: ["goose"],
        reported: ["goose"],
        args: Some(GOOSE_ARGS),
        env: BASE_ENV,
        adapter: None,
        system_prompt: ReportedSystemPrompt::GooseExtension,
        label: None,
        network_env: false,
        tracks_last_message: false,
        goose_meta: true,
        managed_skills: false,
        model_env: GOOSE_MODEL_ENV,
    }
    Claude(ClaudeRuntime) {
        commands: ["claude-agent-acp", "claude-code-acp", "claude-code", "claudecode"],
        persona_ids: ["claude", "claude-agent-acp", "claude-code-acp", "claude-code", "claudecode"],
        reported: [CLAUDE_AGENT_ACP_PACKAGE],
        args: Some(NO_ARGS),
        env: BASE_ENV,
        adapter: Some(StandardAdapter::Claude),
        system_prompt: ReportedSystemPrompt::ClaudeMeta,
        label: Some("claude"),
        network_env: false,
        tracks_last_message: false,
        goose_meta: false,
        managed_skills: false,
        model_env: GOOSE_MODEL_ENV,
    }
    Codex(CodexRuntime) {
        commands: ["codex", "codex-acp"],
        persona_ids: ["codex", "codex-acp"],
        reported: [],
        args: Some(NO_ARGS),
        env: BASE_ENV,
        adapter: Some(StandardAdapter::Codex),
        system_prompt: ReportedSystemPrompt::ProtocolField,
        label: Some("codex"),
        network_env: true,
        tracks_last_message: false,
        goose_meta: false,
        managed_skills: false,
        model_env: GOOSE_MODEL_ENV,
    }
    Agy(AgyRuntime) {
        commands: ["agy"],
        persona_ids: ["agy"],
        reported: [],
        args: Some(AGY_ARGS),
        env: BASE_ENV,
        adapter: None,
        system_prompt: ReportedSystemPrompt::ProtocolField,
        label: Some("gemini"),
        network_env: false,
        tracks_last_message: true,
        goose_meta: false,
        managed_skills: false,
        model_env: GOOSE_MODEL_ENV,
    }
    Gemini(GeminiRuntime) {
        commands: ["gemini"],
        persona_ids: ["gemini"],
        reported: [],
        args: None,
        env: BASE_ENV,
        adapter: None,
        system_prompt: ReportedSystemPrompt::ProtocolField,
        label: None,
        network_env: false,
        tracks_last_message: false,
        goose_meta: false,
        managed_skills: false,
        model_env: GOOSE_MODEL_ENV,
    }
    BuzzAgent(BuzzAgentRuntime) {
        commands: ["buzz-agent"],
        persona_ids: ["buzz-agent"],
        reported: [],
        args: Some(NO_ARGS),
        env: BASE_ENV,
        adapter: None,
        system_prompt: ReportedSystemPrompt::ProtocolField,
        label: Some("buzz-agent"),
        network_env: false,
        tracks_last_message: false,
        goose_meta: true,
        managed_skills: false,
        model_env: BUZZ_AGENT_MODEL_ENV,
    }
    Hermes(HermesRuntime) {
        commands: ["hermes", "hermes-agent", "hermes-acp"],
        persona_ids: ["hermes", "hermes-agent", "hermes-acp"],
        reported: [],
        args: None,
        env: HERMES_ENV,
        adapter: None,
        system_prompt: ReportedSystemPrompt::ProtocolField,
        label: None,
        network_env: false,
        tracks_last_message: false,
        goose_meta: false,
        managed_skills: false,
        model_env: GOOSE_MODEL_ENV,
    }
    Pi(PiRuntime) {
        commands: [PI_ACP_NAME],
        persona_ids: [PI_ACP_NAME],
        reported: [PI_ACP_NAME],
        args: None,
        env: BASE_ENV,
        adapter: None,
        system_prompt: ReportedSystemPrompt::PiMeta,
        label: None,
        network_env: false,
        tracks_last_message: false,
        goose_meta: false,
        managed_skills: true,
        model_env: GOOSE_MODEL_ENV,
    }
}

impl AgentRuntime {
    /// Resolve a fuzzy snapshot runtime hint (`codex-voltage`, `gemini-3-pro`, ...),
    /// defaulting to Claude when none of the known substrings match.
    pub fn from_runtime_hint(hint: &str) -> Self {
        let hint = hint.to_ascii_lowercase();
        if hint.contains("codex") {
            Self::Codex(CodexRuntime)
        } else if hint.contains("buzz-agent") {
            Self::BuzzAgent(BuzzAgentRuntime)
        } else if hint.contains("gemini") {
            Self::Agy(AgyRuntime)
        } else {
            Self::Claude(ClaudeRuntime)
        }
    }

    /// Whether this runtime is [`AgentRuntime::Goose`].
    pub fn is_goose(&self) -> bool {
        matches!(self, Self::Goose(_))
    }
}

impl fmt::Display for AgentRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.canonical_name())
    }
}

/// Raw agent spawn command paired with its normalized runtime identity.
///
/// Normalizing once on construction avoids repeatedly stripping paths,
/// Windows shims (`.exe`/`.cmd`/`.bat`), and separator variants at every gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCommand {
    raw: String,
    identity: String,
}

impl AgentCommand {
    /// Wrap a raw command string and compute its normalized identity once.
    pub fn new(command: &str) -> Self {
        Self {
            raw: command.to_owned(),
            identity: normalize_identity(command),
        }
    }

    /// The original unmodified command string.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// The normalized basename identity used for runtime matching and display.
    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// Resolve this command's [`AgentRuntime`].
    pub fn runtime(&self) -> AgentRuntime {
        AgentRuntime::from_identity(&self.identity)
    }

    /// Consume this command and resolve its [`AgentRuntime`].
    pub fn into_runtime(self) -> AgentRuntime {
        AgentRuntime::from_identity(&self.identity)
    }
}

impl fmt::Display for AgentCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

/// Normalize a command path or shim name to its lowercase hyphenated stem.
fn normalize_identity(command: &str) -> String {
    let normalized = command.trim().replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    let basename = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let lower = basename.to_ascii_lowercase();
    let stem = [".exe", ".cmd", ".bat"]
        .iter()
        .find_map(|extension| lower.strip_suffix(extension))
        .unwrap_or(&lower);
    stem.chars()
        .map(|character| match character {
            ' ' | '_' => '-',
            _ => character,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persona::Provider;

    fn all() -> Vec<AgentRuntime> {
        vec![
            AgentRuntime::Goose(GooseRuntime),
            AgentRuntime::Claude(ClaudeRuntime),
            AgentRuntime::Codex(CodexRuntime),
            AgentRuntime::Agy(AgyRuntime),
            AgentRuntime::Gemini(GeminiRuntime),
            AgentRuntime::BuzzAgent(BuzzAgentRuntime),
            AgentRuntime::Hermes(HermesRuntime),
            AgentRuntime::Pi(PiRuntime),
        ]
    }

    // --- AgentCommand normalization ---

    #[test]
    fn identity_normalizes_paths_shims_and_separators() {
        for (command, expected) in [
            ("goose", "goose"),
            (r"C:\Program Files\Goose\goose.exe", "goose"),
            ("/usr/local/bin/codex-acp", "codex-acp"),
            ("/usr/local/bin/", "bin"),
            ("Claude_Code", "claude-code"),
            ("Claude Code", "claude-code"),
            ("Goose.EXE", "goose"),
            (
                r"C:\Users\test\AppData\Roaming\npm\hermes-acp.cmd",
                "hermes-acp",
            ),
            (r"C:\Tools\Hermes\HERMES-AGENT.BAT", "hermes-agent"),
            ("my-agënt", "my-agënt"),
            ("", ""),
            ("   ", ""),
            ("/", ""),
            ("///", ""),
        ] {
            assert_eq!(
                AgentCommand::new(command).identity(),
                expected,
                "unexpected identity for {command:?}"
            );
        }
    }

    #[test]
    fn command_keeps_the_raw_string() {
        let command = AgentCommand::new("  /usr/local/bin/Codex-ACP  ");
        assert_eq!(command.as_str(), "  /usr/local/bin/Codex-ACP  ");
        assert_eq!(command.identity(), "codex-acp");
        assert_eq!(command.to_string(), "  /usr/local/bin/Codex-ACP  ");
    }

    // --- AgentRuntime::from_command ---

    #[test]
    fn from_command_accepts_every_alias() {
        for runtime in all() {
            for alias in command_aliases(&runtime) {
                assert_eq!(
                    AgentRuntime::from_command(alias),
                    runtime,
                    "alias {alias:?} must parse as {runtime:?}"
                );
            }
        }
    }

    #[test]
    fn from_command_round_trips_canonical_names() {
        for runtime in all() {
            assert_eq!(
                AgentRuntime::from_command(runtime.canonical_name()),
                runtime
            );
        }
    }

    #[test]
    fn from_command_rejects_junk() {
        for command in [
            "",
            "   ",
            "/",
            "goos",
            "goosey",
            "goose-acp",
            "codexx",
            "claude",
            "agy-acp",
            "buzz-agent-x",
            "gooseacp",
            "göose",
        ] {
            let runtime = AgentRuntime::from_command(command);
            assert!(
                matches!(runtime, AgentRuntime::Unknown(_)),
                "{command:?} must not resolve to a known runtime, got {runtime:?}"
            );
            assert_eq!(runtime.default_args(), None);
            assert_eq!(runtime.default_env(), BASE_ENV);
        }
    }

    #[test]
    fn unknown_carries_its_normalized_identity() {
        let runtime = AgentRuntime::from_command("/opt/Tools/My_Agent.EXE");
        let AgentRuntime::Unknown(unknown) = &runtime else {
            panic!("expected Unknown, got {runtime:?}");
        };
        assert_eq!(unknown.identity(), "my-agent");
        assert_eq!(runtime.canonical_name(), "my-agent");
        assert_eq!(runtime.to_string(), "my-agent");
    }

    #[test]
    fn case_and_path_do_not_change_the_runtime() {
        assert_eq!(
            AgentRuntime::from_command("/usr/local/bin/CODEX-ACP"),
            AgentRuntime::Codex(CodexRuntime)
        );
        assert_eq!(
            AgentRuntime::from_command(r"C:\npm\claude-code-acp.cmd"),
            AgentRuntime::Claude(ClaudeRuntime)
        );
    }

    // --- AgentRuntime::from_reported_name ---

    #[test]
    fn reported_names_are_exact() {
        assert_eq!(
            AgentRuntime::from_reported_name("goose"),
            AgentRuntime::Goose(GooseRuntime)
        );
        assert_eq!(
            AgentRuntime::from_reported_name("buzz-pi-acp"),
            AgentRuntime::Pi(PiRuntime)
        );
        assert_eq!(
            AgentRuntime::from_reported_name("@agentclientprotocol/claude-agent-acp"),
            AgentRuntime::Claude(ClaudeRuntime)
        );
    }

    #[test]
    fn reported_names_reject_command_aliases_and_near_misses() {
        for name in [
            "",
            "Goose",
            "GOOSE",
            " goose",
            "goose ",
            "claude-agent-acp",
            "claude-code",
            "@zed-industries/claude-code-acp",
            "@agentclientprotocol/claude-agent-acp-next",
            "codex-acp",
            "buzz-pi-acp.exe",
            "göose",
        ] {
            let runtime = AgentRuntime::from_reported_name(name);
            assert!(
                matches!(runtime, AgentRuntime::Unknown(_)),
                "reported name {name:?} must stay Unknown"
            );
        }
    }

    #[test]
    fn reported_unknown_keeps_the_name_verbatim() {
        let runtime = AgentRuntime::from_reported_name("Some Vendor/Agent 1.0");
        let AgentRuntime::Unknown(unknown) = &runtime else {
            panic!("expected Unknown, got {runtime:?}");
        };
        assert_eq!(unknown.identity(), "Some Vendor/Agent 1.0");
    }

    // --- Default args and env ---

    #[test]
    fn default_args_match_the_previous_table() {
        assert_eq!(
            AgentRuntime::from_command("goose").default_args(),
            Some(GOOSE_ARGS)
        );
        assert_eq!(
            AgentRuntime::from_command("agy").default_args(),
            Some(AGY_ARGS)
        );
        for command in [
            "codex",
            "codex-acp",
            "claude-agent-acp",
            "claude-code-acp",
            "claude-code",
            "claudecode",
            "buzz-agent",
        ] {
            assert_eq!(
                AgentRuntime::from_command(command).default_args(),
                Some(NO_ARGS),
                "{command} takes no launch arguments"
            );
        }
        for command in [
            "hermes",
            "hermes-agent",
            "hermes-acp",
            "buzz-pi-acp",
            "gemini",
            "something-else",
        ] {
            assert_eq!(
                AgentRuntime::from_command(command).default_args(),
                None,
                "{command} must not gain launch arguments"
            );
        }
    }

    #[test]
    fn default_env_matches_the_previous_table() {
        for command in [
            "hermes",
            "hermes-agent",
            "hermes-acp",
            "/opt/hermes/bin/hermes-acp",
            r"C:\Users\test\bin\HERMES_ACP.EXE",
            r"C:\Users\test\AppData\Roaming\npm\hermes-acp.cmd",
        ] {
            assert_eq!(
                AgentRuntime::from_command(command).default_env(),
                &[
                    ("BUZZ_OUTPUT_FORMAT", "agent"),
                    ("HERMES_ACP_SKIP_CONFIGURED_MCP", "1"),
                ],
                "unexpected env defaults for {command}"
            );
        }
        for command in [
            "goose",
            "codex-acp",
            "claude-agent-acp",
            "buzz-agent",
            "",
            "agy",
        ] {
            assert_eq!(
                AgentRuntime::from_command(command).default_env(),
                &[("BUZZ_OUTPUT_FORMAT", "agent")],
                "non-Hermes command must only get the shared env defaults: {command}"
            );
        }
    }

    // --- Runtime capabilities ---

    #[test]
    fn standard_adapter_only_covers_claude_and_codex() {
        for command in [
            "claude-agent-acp",
            "claude-code-acp",
            "claude-code",
            "claudecode",
        ] {
            assert_eq!(
                AgentRuntime::from_command(command).standard_adapter(),
                Some(StandardAdapter::Claude)
            );
        }
        for command in ["codex", "codex-acp"] {
            assert_eq!(
                AgentRuntime::from_command(command).standard_adapter(),
                Some(StandardAdapter::Codex)
            );
        }
        for command in [
            "goose",
            "agy",
            "gemini",
            "buzz-agent",
            "hermes",
            "buzz-pi-acp",
            "nope",
        ] {
            let runtime = AgentRuntime::from_command(command);
            assert_eq!(runtime.standard_adapter(), None);
        }
    }

    #[test]
    fn network_env_is_codex_only() {
        for command in ["codex", "codex-acp", "/usr/local/bin/codex-acp"] {
            assert!(AgentRuntime::from_command(command).needs_network_env());
        }
        for command in ["goose", "claude-agent-acp", "buzz-agent", "agy", "", "nope"] {
            assert!(!AgentRuntime::from_command(command).needs_network_env());
        }
    }

    #[test]
    fn last_message_tracking_is_agy_only() {
        assert!(AgentRuntime::from_command("agy").tracks_last_message());
        assert!(AgentRuntime::from_command("/usr/local/bin/agy").tracks_last_message());
        for command in ["goose", "gemini", "codex-acp", "claude-code", "nope"] {
            assert!(!AgentRuntime::from_command(command).tracks_last_message());
        }
    }

    #[test]
    fn managed_skills_are_injected_for_pi_only() {
        assert!(AgentRuntime::from_command("buzz-pi-acp").injects_managed_skills());
        for command in ["goose", "claude-agent-acp", "buzz-agent", "nope"] {
            assert!(!AgentRuntime::from_command(command).injects_managed_skills());
        }
    }

    #[test]
    fn goose_meta_is_goose_and_buzz_agent() {
        assert!(AgentRuntime::from_command("goose").emits_goose_meta());
        assert!(AgentRuntime::from_command("buzz-agent").emits_goose_meta());
        assert!(!AgentRuntime::from_command("codex-acp").emits_goose_meta());
    }

    #[test]
    fn reported_system_prompt_matches_the_previous_gates() {
        assert_eq!(
            AgentRuntime::from_reported_name("goose").reported_system_prompt(),
            ReportedSystemPrompt::GooseExtension
        );
        assert_eq!(
            AgentRuntime::from_reported_name("buzz-pi-acp").reported_system_prompt(),
            ReportedSystemPrompt::PiMeta
        );
        assert_eq!(
            AgentRuntime::from_reported_name("@agentclientprotocol/claude-agent-acp")
                .reported_system_prompt(),
            ReportedSystemPrompt::ClaudeMeta
        );
        assert_eq!(
            AgentRuntime::from_reported_name("some-other-agent").reported_system_prompt(),
            ReportedSystemPrompt::ProtocolField
        );
    }

    // --- CLI harness labels and snapshot runtime hints ---

    #[test]
    fn harness_labels_round_trip() {
        for label in ["claude", "codex", "gemini", "buzz-agent"] {
            let runtime =
                AgentRuntime::from_harness_label(label).expect("known label must resolve");
            assert_eq!(runtime.harness_label(), Some(label));
        }
    }

    #[test]
    fn gemini_label_resolves_to_the_antigravity_cli() {
        assert_eq!(
            AgentRuntime::from_harness_label("gemini"),
            Some(AgentRuntime::Agy(AgyRuntime))
        );
        assert_eq!(
            AgentRuntime::from_command("agy").harness_label(),
            Some("gemini")
        );
    }

    #[test]
    fn harness_labels_reject_junk() {
        for label in [
            "",
            " claude",
            "Claude",
            "CLAUDE",
            "claude ",
            "claude-agent-acp",
            "buzz_agent",
            "goose",
            "gemíni",
        ] {
            assert_eq!(
                AgentRuntime::from_harness_label(label),
                None,
                "label {label:?} must not resolve"
            );
        }
    }

    #[test]
    fn runtime_hint_keeps_the_fuzzy_results() {
        for (hint, expected) in [
            ("codex", AgentRuntime::Codex(CodexRuntime)),
            ("codex-voltage", AgentRuntime::Codex(CodexRuntime)),
            ("Codex-Voltage", AgentRuntime::Codex(CodexRuntime)),
            ("voltage-codex-5", AgentRuntime::Codex(CodexRuntime)),
            ("buzz-agent", AgentRuntime::BuzzAgent(BuzzAgentRuntime)),
            (
                "voltage/buzz-agent",
                AgentRuntime::BuzzAgent(BuzzAgentRuntime),
            ),
            ("gemini", AgentRuntime::Agy(AgyRuntime)),
            ("GEMINI-3-PRO", AgentRuntime::Agy(AgyRuntime)),
            ("claude", AgentRuntime::Claude(ClaudeRuntime)),
            ("", AgentRuntime::Claude(ClaudeRuntime)),
            ("anything else", AgentRuntime::Claude(ClaudeRuntime)),
            ("agy", AgentRuntime::Claude(ClaudeRuntime)),
        ] {
            assert_eq!(
                AgentRuntime::from_runtime_hint(hint),
                expected,
                "unexpected harness for hint {hint:?}"
            );
        }
    }

    #[test]
    fn runtime_hint_checks_codex_before_gemini() {
        assert_eq!(
            AgentRuntime::from_runtime_hint("codex-gemini"),
            AgentRuntime::Codex(CodexRuntime)
        );
        assert_eq!(
            AgentRuntime::from_runtime_hint("buzz-agent-gemini"),
            AgentRuntime::BuzzAgent(BuzzAgentRuntime)
        );
    }

    // --- Model env projection ---

    #[test]
    fn model_env_is_buzz_agent_for_buzz_agent_and_goose_otherwise() {
        assert_eq!(
            AgentRuntime::from_command("buzz-agent").model_env(),
            BUZZ_AGENT_MODEL_ENV
        );
        for command in ["goose", "claude-agent-acp", "codex-acp", "agy", "nope", ""] {
            assert_eq!(
                AgentRuntime::from_command(command).model_env(),
                GOOSE_MODEL_ENV
            );
        }
    }

    #[test]
    fn model_env_projection_emits_provider_then_model() {
        let model = ModelRef {
            provider: Some(Provider::new("databricks")),
            model: "goose-claude-4-6-opus".to_owned(),
        };
        assert_eq!(
            GOOSE_MODEL_ENV.project(&model),
            vec![
                ("GOOSE_PROVIDER".to_owned(), "databricks".to_owned()),
                ("GOOSE_MODEL".to_owned(), "goose-claude-4-6-opus".to_owned()),
            ]
        );
    }

    #[test]
    fn model_env_projection_emits_buzz_agent_model_before_provider() {
        let model = ModelRef {
            provider: Some(Provider::new("databricks")),
            model: "goose-claude-4-6-opus".to_owned(),
        };
        assert_eq!(
            BUZZ_AGENT_MODEL_ENV.project(&model),
            vec![
                (
                    "BUZZ_AGENT_MODEL".to_owned(),
                    "goose-claude-4-6-opus".to_owned(),
                ),
                ("BUZZ_AGENT_PROVIDER".to_owned(), "databricks".to_owned()),
            ]
        );

        let empty_provider = ModelRef::parse(":foo");
        assert_eq!(
            BUZZ_AGENT_MODEL_ENV.project(&empty_provider),
            vec![
                ("BUZZ_AGENT_MODEL".to_owned(), "foo".to_owned()),
                ("BUZZ_AGENT_PROVIDER".to_owned(), String::new()),
            ]
        );
    }

    #[test]
    fn model_env_projection_omits_an_absent_provider() {
        let model = ModelRef {
            provider: None,
            model: "gpt-4o".to_owned(),
        };
        assert_eq!(
            BUZZ_AGENT_MODEL_ENV.project(&model),
            vec![("BUZZ_AGENT_MODEL".to_owned(), "gpt-4o".to_owned())]
        );
        assert_eq!(
            GOOSE_MODEL_ENV.project(&model),
            vec![("GOOSE_MODEL".to_owned(), "gpt-4o".to_owned())]
        );
    }

    // --- AgentRuntime::from_persona_runtime_id ---

    #[test]
    fn from_persona_runtime_id_accepts_every_declared_id() {
        for runtime in all() {
            for id in persona_runtime_ids(&runtime) {
                assert_eq!(
                    AgentRuntime::from_persona_runtime_id(id),
                    runtime,
                    "persona runtime id {id:?} must parse as {runtime:?}"
                );
            }
            assert_eq!(
                AgentRuntime::from_persona_runtime_id(runtime.canonical_name()),
                runtime,
                "canonical name {} must round-trip through from_persona_runtime_id",
                runtime.canonical_name()
            );
        }
    }

    #[test]
    fn from_persona_runtime_id_rejects_paths_case_shims_and_junk() {
        for id in [
            "",
            "   ",
            "BUZZ_AGENT",
            "Buzz-Agent",
            "/opt/buzz-agent",
            r"C:\bin\buzz-agent.exe",
            "buzz-agent.exe",
            "buzz-agent.cmd",
            "buzz-agent.bat",
            "buzz_agent",
            "buzz agent",
            " buzz-agent",
            "buzz-agent ",
            "buzz-agent-x",
            "búzz-agent",
            "Goose",
            "/usr/local/bin/goose",
            "Claude",
        ] {
            let runtime = AgentRuntime::from_persona_runtime_id(id);
            let AgentRuntime::Unknown(unknown) = &runtime else {
                panic!("persona runtime id {id:?} must stay Unknown, got {runtime:?}");
            };
            assert_eq!(unknown.identity(), id);
            assert_eq!(
                runtime.model_env(),
                GOOSE_MODEL_ENV,
                "unknown persona runtime id {id:?} must use GOOSE_* projection"
            );
        }
    }

    #[test]
    fn model_env_projection_keeps_an_empty_provider() {
        let model = ModelRef::parse(":foo");
        assert_eq!(
            GOOSE_MODEL_ENV.project(&model),
            vec![
                ("GOOSE_PROVIDER".to_owned(), String::new()),
                ("GOOSE_MODEL".to_owned(), "foo".to_owned()),
            ]
        );
    }

    #[test]
    fn variant_structs_own_their_capabilities() {
        assert!(GooseRuntime.emits_goose_meta());
        assert!(!GooseRuntime.needs_network_env());
        assert!(CodexRuntime.needs_network_env());
        assert!(AgyRuntime.tracks_last_message());
        assert!(PiRuntime.injects_managed_skills());
        assert_eq!(BuzzAgentRuntime.model_env(), BUZZ_AGENT_MODEL_ENV);
        assert!(BuzzAgentRuntime.emits_goose_meta());
        assert_eq!(HermesRuntime.default_env(), HERMES_ENV);

        let unknown = UnknownRuntime {
            identity: "custom".to_owned(),
        };
        assert_eq!(unknown.default_args(), None);
        assert_eq!(unknown.default_env(), BASE_ENV);
        assert_eq!(unknown.standard_adapter(), None);
        assert_eq!(
            unknown.reported_system_prompt(),
            ReportedSystemPrompt::ProtocolField
        );
        assert_eq!(unknown.harness_label(), None);
        assert!(!unknown.needs_network_env());
        assert!(!unknown.tracks_last_message());
        assert!(!unknown.emits_goose_meta());
        assert!(!unknown.injects_managed_skills());
        assert_eq!(unknown.model_env(), GOOSE_MODEL_ENV);
    }

    fn command_aliases(runtime: &AgentRuntime) -> &'static [&'static str] {
        match runtime {
            AgentRuntime::Goose(_) => GooseRuntime::COMMAND_ALIASES,
            AgentRuntime::Claude(_) => ClaudeRuntime::COMMAND_ALIASES,
            AgentRuntime::Codex(_) => CodexRuntime::COMMAND_ALIASES,
            AgentRuntime::Agy(_) => AgyRuntime::COMMAND_ALIASES,
            AgentRuntime::Gemini(_) => GeminiRuntime::COMMAND_ALIASES,
            AgentRuntime::BuzzAgent(_) => BuzzAgentRuntime::COMMAND_ALIASES,
            AgentRuntime::Hermes(_) => HermesRuntime::COMMAND_ALIASES,
            AgentRuntime::Pi(_) => PiRuntime::COMMAND_ALIASES,
            AgentRuntime::Unknown(_) => &[],
        }
    }

    fn persona_runtime_ids(runtime: &AgentRuntime) -> &'static [&'static str] {
        match runtime {
            AgentRuntime::Goose(_) => GooseRuntime::PERSONA_RUNTIME_IDS,
            AgentRuntime::Claude(_) => ClaudeRuntime::PERSONA_RUNTIME_IDS,
            AgentRuntime::Codex(_) => CodexRuntime::PERSONA_RUNTIME_IDS,
            AgentRuntime::Agy(_) => AgyRuntime::PERSONA_RUNTIME_IDS,
            AgentRuntime::Gemini(_) => GeminiRuntime::PERSONA_RUNTIME_IDS,
            AgentRuntime::BuzzAgent(_) => BuzzAgentRuntime::PERSONA_RUNTIME_IDS,
            AgentRuntime::Hermes(_) => HermesRuntime::PERSONA_RUNTIME_IDS,
            AgentRuntime::Pi(_) => PiRuntime::PERSONA_RUNTIME_IDS,
            AgentRuntime::Unknown(_) => &[],
        }
    }
}
