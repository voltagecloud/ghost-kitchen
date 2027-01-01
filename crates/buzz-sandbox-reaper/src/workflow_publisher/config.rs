//! Trusted local configuration, enrollment, controller binding, and private
//! bearer token authentication for the isolated workflow draft publisher.
//!
//! Disabled by default (`enabled: false`). All repository mappings, owner keys,
//! and local bare repository paths come exclusively from this trusted config,
//! never from untrusted worker or request inputs.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use buzz_sdk::workflow_draft::is_valid_v2_repo_path;
use nostr::PublicKey;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::config::is_dns_label;

const CONFIG_VERSION: u32 = 1;
const MAX_TOKEN_BYTES: u64 = 4096;

/// Parsed and validated trusted publisher configuration.
#[derive(Debug, Clone)]
pub struct PublisherConfig {
    /// Explicit opt-in switch; defaults to `false` (disabled by default).
    pub enabled: bool,
    /// Trusted developer enrollment and repository bindings, keyed by developer ID.
    pub developers: BTreeMap<String, EnrolledDeveloper>,
}

/// Trusted local enrollment record for one developer.
#[derive(Debug, Clone)]
pub struct EnrolledDeveloper {
    pub id: String,
    pub owner_pubkey: PublicKey,
    /// Allowed controller kitchen IDs bound to this developer (non-empty).
    pub allowed_kitchens: BTreeSet<String>,
    /// Optional explicit allowlist of agent pubkeys; if empty, any valid agent
    /// pubkey distinct from `owner_pubkey` is permitted.
    pub allowed_agents: BTreeSet<PublicKey>,
    /// Approved repositories keyed by exact `OWNER/REPO`.
    pub repositories: BTreeMap<String, ApprovedRepository>,
}

/// Trusted local repository binding and approved path policy.
#[derive(Debug, Clone)]
pub struct ApprovedRepository {
    pub repository: String,
    pub base_ref: String,
    /// Controller `scope.project` IDs mapped to this local repository record.
    pub allowed_projects: BTreeSet<String>,
    /// Approved existing `.github/workflows/*.y(a)ml` paths.
    pub approved_workflows: BTreeSet<String>,
    /// Approved non-`.github/` CI test paths.
    pub approved_ci_tests: BTreeSet<String>,
    /// Trusted local bare repository used for offline tree reconstruction.
    pub local_bare_repo: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPublisherConfig {
    version: u32,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    developers: BTreeMap<String, RawDeveloper>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDeveloper {
    owner_pubkey: String,
    allowed_kitchens: Vec<String>,
    #[serde(default)]
    allowed_agents: Vec<String>,
    repositories: BTreeMap<String, RawRepository>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRepository {
    base_ref: String,
    allowed_projects: Vec<String>,
    #[serde(default)]
    approved_workflows: Vec<String>,
    #[serde(default)]
    approved_ci_tests: Vec<String>,
    local_bare_repo: PathBuf,
}

impl PublisherConfig {
    /// Parse and strictly validate the JSON configuration file.
    pub fn parse(text: &str) -> Result<Self> {
        let raw: RawPublisherConfig =
            serde_json::from_str(text).context("invalid workflow publisher config JSON")?;
        ensure!(
            raw.version == CONFIG_VERSION,
            "unsupported workflow publisher config version {} (expected {CONFIG_VERSION})",
            raw.version
        );
        let mut developers = BTreeMap::new();
        for (dev_id, raw_dev) in raw.developers {
            ensure!(
                dev_id.len() <= 32 && is_dns_label(&dev_id),
                "invalid developer id {dev_id:?}"
            );
            ensure!(
                is_lower_hex_64(&raw_dev.owner_pubkey),
                "developers.{dev_id}.owner_pubkey must be 64 lowercase hex"
            );
            let owner_pubkey = PublicKey::from_hex(&raw_dev.owner_pubkey)
                .with_context(|| format!("developers.{dev_id}.owner_pubkey is invalid"))?;
            ensure!(
                !raw_dev.allowed_kitchens.is_empty(),
                "developers.{dev_id}.allowed_kitchens must be non-empty"
            );
            let mut allowed_kitchens = BTreeSet::new();
            for kitchen in raw_dev.allowed_kitchens {
                ensure!(
                    !kitchen.trim().is_empty() && kitchen.len() <= 128,
                    "developers.{dev_id}.allowed_kitchens contains invalid entry"
                );
                allowed_kitchens.insert(kitchen);
            }
            let mut allowed_agents = BTreeSet::new();
            for agent_hex in raw_dev.allowed_agents {
                ensure!(
                    is_lower_hex_64(&agent_hex),
                    "developers.{dev_id}.allowed_agents must contain 64 lowercase hex keys"
                );
                let pk = PublicKey::from_hex(&agent_hex)
                    .with_context(|| format!("developers.{dev_id}.allowed_agents invalid key"))?;
                ensure!(
                    pk != owner_pubkey,
                    "developers.{dev_id}.allowed_agents cannot contain owner_pubkey"
                );
                allowed_agents.insert(pk);
            }
            ensure!(
                !raw_dev.repositories.is_empty(),
                "developers.{dev_id}.repositories must be non-empty"
            );
            let mut repositories = BTreeMap::new();
            for (repo_name, raw_repo) in raw_dev.repositories {
                ensure!(
                    is_valid_repository(&repo_name),
                    "invalid repository name {repo_name:?}"
                );
                ensure!(
                    is_valid_base_ref(&raw_repo.base_ref),
                    "invalid base_ref for {repo_name:?}"
                );
                ensure!(
                    !raw_repo.allowed_projects.is_empty(),
                    "allowed_projects must be non-empty for {repo_name:?}"
                );
                let mut allowed_projects = BTreeSet::new();
                for proj in raw_repo.allowed_projects {
                    ensure!(
                        !proj.trim().is_empty() && proj.len() <= 128,
                        "invalid allowed_projects entry for {repo_name:?}"
                    );
                    allowed_projects.insert(proj);
                }
                let mut approved_workflows = BTreeSet::new();
                for wf in raw_repo.approved_workflows {
                    ensure!(
                        wf.starts_with(".github/workflows/") && is_valid_v2_repo_path(&wf),
                        "invalid approved_workflows entry {wf:?}"
                    );
                    approved_workflows.insert(wf);
                }
                let mut approved_ci_tests = BTreeSet::new();
                for ci in raw_repo.approved_ci_tests {
                    ensure!(
                        is_valid_v2_repo_path(&ci)
                            && !ci.to_ascii_lowercase().starts_with(".github/"),
                        "invalid approved_ci_tests entry {ci:?}"
                    );
                    approved_ci_tests.insert(ci);
                }
                ensure!(
                    !approved_workflows.is_empty() || !approved_ci_tests.is_empty(),
                    "repository {repo_name:?} must name at least one approved workflow or CI test path"
                );
                ensure!(
                    raw_repo.local_bare_repo.is_absolute(),
                    "local_bare_repo for {repo_name:?} must be an absolute path"
                );
                repositories.insert(
                    repo_name.clone(),
                    ApprovedRepository {
                        repository: repo_name,
                        base_ref: raw_repo.base_ref,
                        allowed_projects,
                        approved_workflows,
                        approved_ci_tests,
                        local_bare_repo: raw_repo.local_bare_repo,
                    },
                );
            }
            developers.insert(
                dev_id.clone(),
                EnrolledDeveloper {
                    id: dev_id,
                    owner_pubkey,
                    allowed_kitchens,
                    allowed_agents,
                    repositories,
                },
            );
        }
        Ok(Self {
            enabled: raw.enabled,
            developers,
        })
    }

    /// Look up a developer and repository binding from trusted local records.
    pub fn resolve_binding(
        &self,
        developer_id: &str,
        owner: &PublicKey,
        agent: &PublicKey,
        kitchen: &str,
        project: &str,
        repository: &str,
    ) -> Result<(&EnrolledDeveloper, &ApprovedRepository), &'static str> {
        let dev = self
            .developers
            .get(developer_id)
            .ok_or("unknown enrolled developer")?;
        if &dev.owner_pubkey != owner {
            return Err("owner does not match enrolled developer owner");
        }
        if agent == &dev.owner_pubkey {
            return Err("agent pubkey cannot equal enrolled owner pubkey");
        }
        if !dev.allowed_agents.is_empty() && !dev.allowed_agents.contains(agent) {
            return Err("agent pubkey is not allowed for enrolled developer");
        }
        if !dev.allowed_kitchens.contains(kitchen) {
            return Err("controller kitchen is not bound to enrolled developer");
        }
        let repo = dev
            .repositories
            .get(repository)
            .ok_or("repository is not approved for enrolled developer")?;
        if !repo.allowed_projects.contains(project) {
            return Err("controller project is not bound to approved repository");
        }
        Ok((dev, repo))
    }
}

/// Read a private secret/bearer token file fail-closed (regular file or
/// in-directory Kubernetes Secret symlink, mode `0400`/`0440`/`0600`,
/// non-empty, bounded size).
pub fn read_private_token(path: &Path) -> Result<Zeroizing<String>> {
    let lmeta = std::fs::symlink_metadata(path)
        .with_context(|| format!("stat private token file {}", path.display()))?;
    if lmeta.file_type().is_symlink() {
        let target = std::fs::read_link(path)
            .with_context(|| format!("read private token symlink {}", path.display()))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .context("private token symlink has no parent directory")?;
        let canon_parent = std::fs::canonicalize(parent)
            .with_context(|| format!("resolve parent dir {}", parent.display()))?;
        let canon_target = std::fs::canonicalize(path)
            .with_context(|| format!("resolve private token symlink {}", path.display()))?;
        ensure!(
            target.is_relative() && canon_target.starts_with(&canon_parent),
            "private token symlink must stay within its mount directory"
        );
    } else {
        ensure!(lmeta.is_file(), "private token file must be a regular file");
        let mode = lmeta.mode() & 0o7777;
        if !matches!(mode, 0o400 | 0o440 | 0o600) {
            bail!("private token file has unsafe permissions {mode:04o}");
        }
    }
    let file =
        File::open(path).with_context(|| format!("open private token file {}", path.display()))?;
    let fmeta = file
        .metadata()
        .with_context(|| format!("fstat private token file {}", path.display()))?;
    let identity_ok = if lmeta.file_type().is_symlink() {
        true
    } else {
        fmeta.dev() == lmeta.dev() && fmeta.ino() == lmeta.ino() && fmeta.uid() == lmeta.uid()
    };
    ensure!(
        fmeta.is_file() && identity_ok && matches!(fmeta.mode() & 0o7777, 0o400 | 0o440 | 0o600),
        "private token file changed or has unsafe permissions"
    );
    let mut raw = Zeroizing::new(String::new());
    file.take(MAX_TOKEN_BYTES + 1)
        .read_to_string(&mut raw)
        .with_context(|| format!("read private token file {}", path.display()))?;
    ensure!(
        raw.len() as u64 <= MAX_TOKEN_BYTES,
        "private token file exceeds maximum size"
    );
    let trimmed = Zeroizing::new(raw.trim().to_owned());
    ensure!(!trimmed.is_empty(), "private token file is empty");
    Ok(trimmed)
}

/// Constant-time bearer token equality via SHA-256 digest and length comparison.
pub fn constant_time_token_eq(presented: &[u8], expected: &[u8]) -> bool {
    let presented_hash = Sha256::digest(presented);
    let expected_hash = Sha256::digest(expected);
    let hashes_match = bool::from(presented_hash.as_slice().ct_eq(expected_hash.as_slice()));
    let len_match = bool::from(presented.len().ct_eq(&expected.len()));
    hashes_match && len_match
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_valid_repository(s: &str) -> bool {
    if s.is_empty() || s.len() > 256 {
        return false;
    }
    let Some((owner, repo)) = s.split_once('/') else {
        return false;
    };
    if repo.contains('/') || owner.is_empty() || repo.is_empty() {
        return false;
    }
    if matches!(owner, "." | "..") || matches!(repo, "." | "..") {
        return false;
    }
    [owner, repo].iter().all(|part| {
        part.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    })
}

fn is_valid_base_ref(s: &str) -> bool {
    let bytes = s.as_bytes();
    if !(1..=100).contains(&bytes.len()) || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    if s.contains("..") || s.contains("//") || s.ends_with('/') || s.ends_with(".lock") {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
}
