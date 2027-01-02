//! Isolated Git tree reconstruction and fail-closed diff/workflow safety checks.
//!
//! Reconstructs candidate trees directly in a temporary index file inside a
//! bare repository with hooks, filters, and fsmonitor disabled. Proposal code
//! is never checked out or executed.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use buzz_sdk::workflow_draft::is_valid_v2_repo_path;
use serde_yaml::Value as YamlValue;
use tempfile::TempDir;

use super::contract::is_lower_hex;

/// Hard wall-clock timeout for local Git verification commands.
const GIT_CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum accepted size for a single modified workflow YAML blob (256 KiB).
const MAX_WORKFLOW_BYTES: usize = 256 * 1024;

/// Dangerous triggers forbidden in workflow drafts.
const DANGEROUS_TRIGGERS: &[&str] = &[
    "pull_request_target",
    "workflow_run",
    "issue_comment",
    "discussion",
    "discussion_comment",
];

/// Dangerous permission scopes that must never be `write`.
const DANGEROUS_PERMISSION_SCOPES: &[&str] = &[
    "actions",
    "attestations",
    "checks",
    "contents",
    "deployments",
    "id-token",
    "issues",
    "models",
    "packages",
    "pages",
    "pull-requests",
    "repository-projects",
    "security-events",
    "statuses",
];

/// OIDC / cloud credential action prefixes forbidden to add.
const OIDC_INDICATORS: &[&str] = &[
    "aws-actions/configure-aws-credentials",
    "google-github-actions/auth",
    "azure/login",
    "role-to-assume",
];

/// Untrusted GitHub event expressions enabling script injection in PR workflows.
const UNTRUSTED_EXPR_FRAGMENTS: &[&str] = &[
    "github.event.pull_request.title",
    "github.event.pull_request.body",
    "github.event.pull_request.head.ref",
    "github.event.pull_request.head.label",
    "github.event.issue.title",
    "github.event.issue.body",
    "github.event.comment.body",
    "github.event.review.body",
    "github.event.head_commit.message",
    "github.head_ref",
];

/// Error returned when tree reconstruction, diff checks, or workflow safety checks fail.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct GitCheckError(pub String);

/// Result of independently reconstructing and validating a candidate tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCandidateTree {
    pub tree_oid: String,
    pub changed_paths: Vec<String>,
}

/// Independently reconstruct `candidate_tree` from `patch_bytes` on top of
/// `base_oid` in `bare_repo` and validate the full diff, paths, modes, case
/// collisions, and structural workflow safety fail-closed.
pub fn reconstruct_and_verify_tree(
    bare_repo: &Path,
    base_oid: &str,
    expected_candidate_tree: &str,
    patch_bytes: &[u8],
    approved_workflows: &BTreeSet<String>,
    approved_ci_tests: &BTreeSet<String>,
    expected_paths: &[String],
) -> Result<VerifiedCandidateTree, GitCheckError> {
    if !bare_repo.is_dir() {
        return Err(GitCheckError(
            "trusted local bare repository is missing".into(),
        ));
    }
    let tmp = TempDir::new().map_err(|_| GitCheckError("could not allocate temp index".into()))?;
    let index_path = tmp.path().join("index");

    // Verify base_oid is a real commit object in the local bare repo.
    let base_type = run_git(bare_repo, &index_path, &["cat-file", "-t", base_oid], None)?;
    if base_type.trim() != "commit" {
        return Err(GitCheckError(
            "base OID is not a commit in local repository".into(),
        ));
    }

    // Reconstruct the candidate tree in the isolated temporary index.
    run_git(bare_repo, &index_path, &["read-tree", base_oid], None)?;
    run_git(
        bare_repo,
        &index_path,
        &["apply", "--cached", "--binary", "--whitespace=nowarn", "-"],
        Some(patch_bytes),
    )
    .map_err(|_| GitCheckError("private patch failed to apply cleanly onto pinned base".into()))?;
    let recomputed_tree = run_git(bare_repo, &index_path, &["write-tree"], None)?
        .trim()
        .to_owned();
    if recomputed_tree != expected_candidate_tree {
        return Err(GitCheckError(
            "recomputed candidate tree does not match authorized candidate_tree".into(),
        ));
    }

    // Inspect the complete diff from base_oid to recomputed_tree.
    let raw_diff = run_git_bytes(
        bare_repo,
        &index_path,
        &[
            "diff-tree",
            "--no-renames",
            "--raw",
            "-r",
            "-z",
            base_oid,
            &recomputed_tree,
        ],
        None,
    )?;
    if raw_diff.is_empty() {
        return Err(GitCheckError("candidate diff is empty".into()));
    }

    let mut tokens: Vec<&[u8]> = raw_diff.split(|&b| b == 0).collect();
    if tokens.last().is_some_and(|t| t.is_empty()) {
        tokens.pop();
    }
    if tokens.is_empty() || !tokens.len().is_multiple_of(2) {
        return Err(GitCheckError("malformed git diff-tree output".into()));
    }

    let mut changed_paths = Vec::with_capacity(tokens.len() / 2);
    let mut approved_seen = false;
    let mut unapproved_seen = Vec::new();
    let mut workflow_entries = Vec::new();

    for pair in tokens.as_chunks::<2>().0 {
        let meta = std::str::from_utf8(pair[0])
            .map_err(|_| GitCheckError("non-UTF-8 diff metadata".into()))?;
        let path = std::str::from_utf8(pair[1])
            .map_err(|_| GitCheckError("non-UTF-8 path in candidate diff".into()))?;
        if !path.is_ascii() {
            return Err(GitCheckError("non-ASCII path is not permitted".into()));
        }
        let parsed = parse_diff_meta(meta)?;
        if parsed.status != "A" && parsed.status != "M" {
            return Err(GitCheckError(format!(
                "forbidden change type {} for {path}",
                parsed.status
            )));
        }
        let mode_ok = parsed.new_mode == "100644"
            && ((parsed.status == "M" && parsed.old_mode == "100644")
                || (parsed.status == "A" && parsed.old_mode == "000000"));
        if !mode_ok {
            return Err(GitCheckError(format!(
                "forbidden file mode or special file ({}->{}) for {path}",
                parsed.old_mode, parsed.new_mode
            )));
        }

        let in_approved = is_valid_v2_repo_path(path)
            && (approved_workflows.contains(path) || approved_ci_tests.contains(path));
        if in_approved {
            approved_seen = true;
        } else {
            unapproved_seen.push(path.to_owned());
        }
        changed_paths.push(path.to_owned());
        if approved_workflows.contains(path) {
            workflow_entries.push((
                path.to_owned(),
                parsed.status.to_owned(),
                parsed.old_oid.to_owned(),
                parsed.new_oid.to_owned(),
            ));
        }
    }

    if !unapproved_seen.is_empty() {
        if approved_seen {
            return Err(GitCheckError(
                "mixed approved and unapproved paths in candidate diff".into(),
            ));
        }
        return Err(GitCheckError("unapproved paths in candidate diff".into()));
    }

    changed_paths.sort();
    // Ensure uniqueness and no case collisions among changed paths.
    let mut lower_seen = BTreeSet::new();
    for p in &changed_paths {
        if !lower_seen.insert(p.to_ascii_lowercase()) {
            return Err(GitCheckError(
                "case-colliding paths in candidate diff".into(),
            ));
        }
    }
    if changed_paths != expected_paths {
        return Err(GitCheckError(
            "candidate diff paths do not match authorized paths".into(),
        ));
    }

    check_github_case_collisions(bare_repo, &index_path, &recomputed_tree, &changed_paths)?;

    for (path, status, old_oid, new_oid) in workflow_entries {
        if status != "M" {
            return Err(GitCheckError(format!(
                "approved workflow {path} must already exist in base (status={status})"
            )));
        }
        let size_str = run_git(bare_repo, &index_path, &["cat-file", "-s", &new_oid], None)?;
        let size: usize = size_str
            .trim()
            .parse()
            .map_err(|_| GitCheckError("invalid workflow blob size".into()))?;
        if size == 0 || size > MAX_WORKFLOW_BYTES {
            return Err(GitCheckError(format!(
                "workflow {path} is empty or exceeds size limit"
            )));
        }
        let base_blob = run_git(
            bare_repo,
            &index_path,
            &["cat-file", "blob", &old_oid],
            None,
        )?;
        let cand_blob = run_git(
            bare_repo,
            &index_path,
            &["cat-file", "blob", &new_oid],
            None,
        )?;
        review_workflow_yaml(&path, &base_blob, &cand_blob)?;
    }

    Ok(VerifiedCandidateTree {
        tree_oid: recomputed_tree,
        changed_paths,
    })
}

struct DiffMeta<'a> {
    old_mode: &'a str,
    new_mode: &'a str,
    old_oid: &'a str,
    new_oid: &'a str,
    status: &'a str,
}

fn parse_diff_meta(meta: &str) -> Result<DiffMeta<'_>, GitCheckError> {
    let rest = meta
        .strip_prefix(':')
        .ok_or_else(|| GitCheckError("malformed diff-tree header".into()))?;
    let parts: Vec<&str> = rest.split(' ').collect();
    if parts.len() != 5 {
        return Err(GitCheckError("unsupported git diff-tree entry".into()));
    }
    let [old_mode, new_mode, old_oid, new_oid, status] =
        [parts[0], parts[1], parts[2], parts[3], parts[4]];
    if old_mode.len() != 6
        || !old_mode.bytes().all(|b| (b'0'..=b'7').contains(&b))
        || new_mode.len() != 6
        || !new_mode.bytes().all(|b| (b'0'..=b'7').contains(&b))
        || !is_lower_hex(old_oid, 40)
        || !is_lower_hex(new_oid, 40)
        || status.is_empty()
    {
        return Err(GitCheckError("malformed git diff-tree fields".into()));
    }
    Ok(DiffMeta {
        old_mode,
        new_mode,
        old_oid,
        new_oid,
        status,
    })
}

fn check_github_case_collisions(
    bare_repo: &Path,
    index_path: &Path,
    tree_oid: &str,
    changed_paths: &[String],
) -> Result<(), GitCheckError> {
    let top = run_git_bytes(
        bare_repo,
        index_path,
        &["ls-tree", "-z", "--name-only", tree_oid],
        None,
    )?;
    for entry in top.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        if entry.eq_ignore_ascii_case(b".github") && entry != b".github" {
            return Err(GitCheckError("ambiguous .github directory case".into()));
        }
    }
    if changed_paths
        .iter()
        .any(|p| p.starts_with(".github/workflows/"))
    {
        let gh = run_git_bytes(
            bare_repo,
            index_path,
            &["ls-tree", "-z", "--name-only", tree_oid, "--", ".github/"],
            None,
        )?;
        for entry in gh.split(|&b| b == 0).filter(|e| !e.is_empty()) {
            if entry.eq_ignore_ascii_case(b".github/workflows") && entry != b".github/workflows" {
                return Err(GitCheckError(
                    "ambiguous .github/workflows directory case".into(),
                ));
            }
        }
        let wf = run_git_bytes(
            bare_repo,
            index_path,
            &[
                "ls-tree",
                "-z",
                "--name-only",
                tree_oid,
                "--",
                ".github/workflows/",
            ],
            None,
        )?;
        let mut seen: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        for entry in wf.split(|&b| b == 0).filter(|e| !e.is_empty()) {
            let low = entry.to_ascii_lowercase();
            if let Some(prev) = seen.get(&low) {
                if prev.as_slice() != entry {
                    return Err(GitCheckError(
                        "case-colliding workflow entry in .github/workflows/".into(),
                    ));
                }
            } else {
                seen.insert(low, entry.to_vec());
            }
        }
    }
    Ok(())
}

/// Fail-closed structural YAML + static safety review of a modified GitHub Actions workflow.
pub fn review_workflow_yaml(
    path: &str,
    base_text: &str,
    candidate_text: &str,
) -> Result<(), GitCheckError> {
    let base_doc: YamlValue = serde_yaml::from_str(base_text)
        .map_err(|_| GitCheckError(format!("{path}: base workflow is not valid YAML")))?;
    let cand_doc: YamlValue = serde_yaml::from_str(candidate_text)
        .map_err(|_| GitCheckError(format!("{path}: candidate workflow is not valid YAML")))?;

    let base_map = base_doc.as_mapping().ok_or_else(|| {
        GitCheckError(format!("{path}: base workflow root must be a YAML mapping"))
    })?;
    let cand_map = cand_doc.as_mapping().ok_or_else(|| {
        GitCheckError(format!(
            "{path}: candidate workflow root must be a YAML mapping"
        ))
    })?;

    let mut findings: Vec<String> = Vec::new();

    // 1. Permissions (workflow-level and job-level): forbid write-all, any write scope, or relaxing {}.
    check_permissions(path, base_map, cand_map, &mut findings);

    // 2. Triggers (`on:`): forbid dangerous triggers and any newly added trigger.
    let base_triggers = extract_triggers(base_map);
    let cand_triggers = extract_triggers(cand_map);
    if cand_triggers.is_empty() {
        findings.push(format!("{path}: missing or unparseable workflow triggers"));
    }
    for bad in DANGEROUS_TRIGGERS {
        if cand_triggers.contains(*bad) {
            findings.push(format!("{path}: forbidden privileged trigger {bad}"));
        }
    }
    let added_triggers: Vec<_> = cand_triggers.difference(&base_triggers).cloned().collect();
    if !added_triggers.is_empty() {
        findings.push(format!(
            "{path}: unapproved trigger addition {added_triggers:?}"
        ));
    }

    // 3. Jobs: runners, external actions, reusable workflows, environments, privileged containers.
    let base_jobs = extract_jobs_map(base_map);
    let cand_jobs = extract_jobs_map(cand_map);
    if cand_jobs.is_none() {
        findings.push(format!("{path}: workflow must define a jobs mapping"));
    }
    let base_runners = extract_all_runners(base_jobs);
    let cand_runners = extract_all_runners(cand_jobs);
    for runner in &cand_runners {
        if runner.to_ascii_lowercase().contains("self-hosted") {
            findings.push(format!("{path}: self-hosted runner is forbidden"));
        }
    }
    let added_runners: Vec<_> = cand_runners.difference(&base_runners).cloned().collect();
    if !added_runners.is_empty() {
        findings.push(format!(
            "{path}: unapproved runner change {added_runners:?}"
        ));
    }

    if let Some(jobs) = cand_jobs {
        for (job_key, job_val) in jobs {
            let job_name = job_key.as_str().unwrap_or("<non-string-job>");
            let Some(job_map) = job_val.as_mapping() else {
                findings.push(format!("{path}: job {job_name} must be a mapping"));
                continue;
            };
            let base_job_map = base_jobs
                .and_then(|bj| bj.get(job_key))
                .and_then(YamlValue::as_mapping);

            // Job-level permissions.
            check_job_permissions(path, job_name, base_job_map, job_map, &mut findings);

            // Job-level reusable workflow (`uses`) and `secrets: inherit`.
            if let Some(uses_val) = mapping_get_str(job_map, "uses") {
                if !is_pinned_external_uses(uses_val) {
                    findings.push(format!(
                        "{path}: job {job_name} has unpinned reusable workflow {uses_val}"
                    ));
                }
            }
            if let Some(secrets_val) = mapping_get(job_map, "secrets") {
                if secrets_val
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("inherit"))
                {
                    findings.push(format!(
                        "{path}: job {job_name} uses forbidden secrets: inherit"
                    ));
                }
            }

            // Job-level environment must not be added or modified.
            let base_env = base_job_map.and_then(|m| mapping_get(m, "environment"));
            let cand_env = mapping_get(job_map, "environment");
            if cand_env != base_env {
                findings.push(format!(
                    "{path}: job {job_name} environment configuration changed"
                ));
            }

            // Privileged job containers or services.
            if let Some(container) = mapping_get(job_map, "container") {
                if contains_privileged_container(container) {
                    findings.push(format!(
                        "{path}: job {job_name} configures privileged container"
                    ));
                }
            }
            if let Some(services) = mapping_get(job_map, "services").and_then(YamlValue::as_mapping)
            {
                for (_, svc) in services {
                    if contains_privileged_container(svc) {
                        findings.push(format!(
                            "{path}: job {job_name} configures privileged service container"
                        ));
                    }
                }
            }

            // Step-level checks: uses pinning, unsafe checkout ref, untrusted expressions.
            if let Some(steps) = mapping_get(job_map, "steps").and_then(YamlValue::as_sequence) {
                for step in steps {
                    let Some(step_map) = step.as_mapping() else {
                        continue;
                    };
                    if let Some(uses_val) = mapping_get_str(step_map, "uses") {
                        if !is_pinned_external_uses(uses_val) {
                            findings.push(format!("{path}: unpinned external action {uses_val}"));
                        }
                    }
                    if let Some(with_map) =
                        mapping_get(step_map, "with").and_then(YamlValue::as_mapping)
                    {
                        if let Some(ref_val) = mapping_get_str(with_map, "ref") {
                            if ref_val
                                .to_ascii_lowercase()
                                .contains("github.event.pull_request.head.")
                            {
                                findings.push(format!(
                                    "{path}: unsafe pull_request head checkout ref detected"
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. OIDC / cloud credential indicators.
    let base_lower = base_text.to_ascii_lowercase();
    let cand_lower = candidate_text.to_ascii_lowercase();
    for indicator in OIDC_INDICATORS {
        if cand_lower.contains(indicator) && !base_lower.contains(indicator) {
            findings.push(format!(
                "{path}: OIDC or cloud credential configuration ({indicator}) is forbidden"
            ));
        }
    }

    // 5. PR execution safety: untrusted event expression interpolation anywhere in workflow.
    if contains_untrusted_expression(candidate_text) {
        findings.push(format!(
            "{path}: untrusted PR/issue expression interpolation detected"
        ));
    }

    if !findings.is_empty() {
        return Err(GitCheckError(findings.join("; ")));
    }
    Ok(())
}

fn mapping_get<'a>(map: &'a serde_yaml::Mapping, key: &str) -> Option<&'a YamlValue> {
    map.get(YamlValue::String(key.to_owned()))
}

fn mapping_get_str<'a>(map: &'a serde_yaml::Mapping, key: &str) -> Option<&'a str> {
    mapping_get(map, key).and_then(YamlValue::as_str)
}

fn extract_jobs_map(root: &serde_yaml::Mapping) -> Option<&serde_yaml::Mapping> {
    mapping_get(root, "jobs").and_then(YamlValue::as_mapping)
}

fn check_permissions(
    path: &str,
    base_map: &serde_yaml::Mapping,
    cand_map: &serde_yaml::Mapping,
    findings: &mut Vec<String>,
) {
    let base_perms = mapping_get(base_map, "permissions");
    let cand_perms = mapping_get(cand_map, "permissions");
    match (base_perms, cand_perms) {
        (Some(base), None) => {
            if is_empty_mapping(base) {
                findings.push(format!("{path}: workflow permissions: {{}} was relaxed"));
            } else {
                findings.push(format!("{path}: workflow permissions block was removed"));
            }
        }
        (Some(base), Some(cand)) => {
            if is_empty_mapping(base) && !is_empty_mapping(cand) {
                findings.push(format!("{path}: workflow permissions: {{}} was relaxed"));
            }
            if has_dangerous_permission(cand) {
                findings.push(format!(
                    "{path}: write permissions or permission escalation detected"
                ));
            }
        }
        (None, Some(cand)) => {
            if has_dangerous_permission(cand) {
                findings.push(format!(
                    "{path}: write permissions or permission escalation detected"
                ));
            }
        }
        (None, None) => {}
    }
}

fn check_job_permissions(
    path: &str,
    job_name: &str,
    base_job: Option<&serde_yaml::Mapping>,
    cand_job: &serde_yaml::Mapping,
    findings: &mut Vec<String>,
) {
    let base_perms = base_job.and_then(|m| mapping_get(m, "permissions"));
    let cand_perms = mapping_get(cand_job, "permissions");
    match (base_perms, cand_perms) {
        (Some(base), None) => {
            if is_empty_mapping(base) {
                findings.push(format!(
                    "{path}: job {job_name} permissions: {{}} was relaxed"
                ));
            } else {
                findings.push(format!(
                    "{path}: job {job_name} permissions block was removed"
                ));
            }
        }
        (Some(base), Some(cand)) => {
            if is_empty_mapping(base) && !is_empty_mapping(cand) {
                findings.push(format!(
                    "{path}: job {job_name} permissions: {{}} was relaxed"
                ));
            }
            if has_dangerous_permission(cand) {
                findings.push(format!(
                    "{path}: job {job_name} has forbidden write permissions"
                ));
            }
        }
        (None, Some(cand)) => {
            if has_dangerous_permission(cand) {
                findings.push(format!(
                    "{path}: job {job_name} has forbidden write permissions"
                ));
            }
        }
        (None, None) => {}
    }
}

fn is_empty_mapping(val: &YamlValue) -> bool {
    val.as_mapping().is_some_and(|m| m.is_empty())
}

fn has_dangerous_permission(val: &YamlValue) -> bool {
    if let Some(s) = val.as_str() {
        return !s.eq_ignore_ascii_case("read-all");
    }
    if let Some(map) = val.as_mapping() {
        for (k, v) in map {
            let Some(scope) = k.as_str() else {
                return true;
            };
            let Some(level) = v.as_str() else {
                return true;
            };
            if level.eq_ignore_ascii_case("write")
                && DANGEROUS_PERMISSION_SCOPES
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(scope))
            {
                return true;
            }
            // Fail closed on unknown write or non-read/none permission levels too.
            if !level.eq_ignore_ascii_case("read") && !level.eq_ignore_ascii_case("none") {
                return true;
            }
        }
        return false;
    }
    // Any non-string, non-mapping permissions value fails closed.
    true
}

fn extract_triggers(root: &serde_yaml::Mapping) -> BTreeSet<String> {
    let mut triggers = BTreeSet::new();
    // YAML 1.1 parsers may decode unquoted `on:` as Bool(true).
    let on_val = mapping_get(root, "on").or_else(|| root.get(YamlValue::Bool(true)));
    let Some(val) = on_val else {
        return triggers;
    };
    if let Some(s) = val.as_str() {
        triggers.insert(s.to_owned());
    } else if let Some(seq) = val.as_sequence() {
        for item in seq {
            if let Some(s) = item.as_str() {
                triggers.insert(s.to_owned());
            }
        }
    } else if let Some(map) = val.as_mapping() {
        for (k, _) in map {
            if let Some(s) = k.as_str() {
                triggers.insert(s.to_owned());
            }
        }
    }
    triggers
}

fn extract_all_runners(jobs: Option<&serde_yaml::Mapping>) -> BTreeSet<String> {
    let mut runners = BTreeSet::new();
    let Some(jobs) = jobs else {
        return runners;
    };
    for (_, job_val) in jobs {
        let Some(job_map) = job_val.as_mapping() else {
            continue;
        };
        let Some(runs_on) = mapping_get(job_map, "runs-on") else {
            continue;
        };
        collect_runner_strings(runs_on, &mut runners);
    }
    runners
}

fn collect_runner_strings(val: &YamlValue, out: &mut BTreeSet<String>) {
    if let Some(s) = val.as_str() {
        out.insert(s.trim().to_owned());
    } else if let Some(seq) = val.as_sequence() {
        for item in seq {
            collect_runner_strings(item, out);
        }
    } else if let Some(map) = val.as_mapping() {
        for (_, v) in map {
            collect_runner_strings(v, out);
        }
    }
}

fn is_pinned_external_uses(uses_ref: &str) -> bool {
    let trimmed = uses_ref.trim();
    if trimmed.starts_with("./") {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("docker://") {
        return rest
            .rsplit_once("@sha256:")
            .is_some_and(|(_, digest)| is_lower_hex(digest, 64));
    }
    trimmed
        .rsplit_once('@')
        .is_some_and(|(name, pin)| !name.is_empty() && is_lower_hex(pin, 40))
}

fn contains_privileged_container(val: &YamlValue) -> bool {
    let Some(map) = val.as_mapping() else {
        return false;
    };
    if mapping_get(map, "privileged")
        .and_then(YamlValue::as_bool)
        .unwrap_or(false)
    {
        return true;
    }
    if let Some(opts) = mapping_get_str(map, "options") {
        if opts.to_ascii_lowercase().contains("--privileged") {
            return true;
        }
    }
    false
}

fn contains_untrusted_expression(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(start) = rest.find("${{") {
        let after = &rest[start + 3..];
        let Some(end) = after.find("}}") else {
            // Unclosed expression fails closed if it mentions github.event.
            return after.contains("github.event.") || after.contains("github.head_ref");
        };
        let expr = &after[..end];
        if UNTRUSTED_EXPR_FRAGMENTS.iter().any(|f| expr.contains(f)) {
            return true;
        }
        if expr.contains("github.event.commits[") && expr.contains(".message") {
            return true;
        }
        rest = &after[end + 2..];
    }
    false
}

fn run_git(
    bare_repo: &Path,
    index_path: &Path,
    args: &[&str],
    stdin_data: Option<&[u8]>,
) -> Result<String, GitCheckError> {
    let bytes = run_git_bytes(bare_repo, index_path, args, stdin_data)?;
    String::from_utf8(bytes).map_err(|_| GitCheckError("git output was not valid UTF-8".into()))
}

fn run_git_bytes(
    bare_repo: &Path,
    index_path: &Path,
    args: &[&str],
    stdin_data: Option<&[u8]>,
) -> Result<Vec<u8>, GitCheckError> {
    let mut cmd = Command::new("git");
    cmd.env_clear()
        .env(
            "PATH",
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
        )
        .env("GIT_DIR", bare_repo)
        .env("GIT_INDEX_FILE", index_path)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.autocrlf=false",
            "-c",
            "protocol.file.allow=never",
        ])
        .args(args)
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = run_command_with_timeout(&mut cmd, stdin_data, GIT_CHECK_TIMEOUT)?;
    if !output.status.success() {
        return Err(GitCheckError("git verification command failed".into()));
    }
    Ok(output.stdout)
}

pub(crate) fn run_command_with_timeout(
    cmd: &mut Command,
    stdin_data: Option<&[u8]>,
    timeout: Duration,
) -> Result<Output, GitCheckError> {
    let mut child = cmd
        .spawn()
        .map_err(|_| GitCheckError("failed to execute git".into()))?;
    let child_stdin = child.stdin.take();
    let child_stdout = child.stdout.take();
    let child_stderr = child.stderr.take();

    std::thread::scope(|scope| {
        let stdin_handle = stdin_data.and_then(|data| {
            child_stdin.map(|mut stdin| {
                scope.spawn(move || {
                    let res = stdin.write_all(data);
                    drop(stdin);
                    res
                })
            })
        });
        let stdout_handle = child_stdout.map(|mut stdout| {
            scope.spawn(move || {
                let mut buf = Vec::new();
                let _ = stdout.read_to_end(&mut buf);
                buf
            })
        });
        let stderr_handle = child_stderr.map(|mut stderr| {
            scope.spawn(move || {
                let mut buf = Vec::new();
                let _ = stderr.read_to_end(&mut buf);
                buf
            })
        });

        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(GitCheckError("git verification command timed out".into()));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(GitCheckError("failed waiting for git".into()));
                }
            }
        };

        if let Some(handle) = stdin_handle {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(_)) if !status.success() => {}
                _ => {
                    return Err(GitCheckError("failed to write patch to git stdin".into()));
                }
            }
        }
        let stdout = stdout_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let stderr = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        Ok(Output {
            status,
            stdout,
            stderr,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PINNED: &str = "1111111111111111111111111111111111111111";

    #[test]
    fn review_workflow_yaml_rejects_deleted_workflow_permissions_block() {
        let base = format!(
            "name: CI\non:\n  pull_request:\npermissions:\n  contents: read\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@{PINNED}\n"
        );
        let cand = format!(
            "name: CI\non:\n  pull_request:\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@{PINNED}\n"
        );
        let err = review_workflow_yaml(".github/workflows/ci.yml", &base, &cand)
            .expect_err("deleting workflow-level permissions block must be rejected");
        assert!(
            err.0.contains("workflow permissions block was removed"),
            "unexpected error: {}",
            err.0
        );
    }

    #[test]
    fn review_workflow_yaml_rejects_deleted_job_permissions_block() {
        let base = format!(
            "name: CI\non:\n  pull_request:\npermissions:\n  contents: read\njobs:\n  test:\n    runs-on: ubuntu-latest\n    permissions:\n      contents: read\n    steps:\n      - uses: actions/checkout@{PINNED}\n"
        );
        let cand = format!(
            "name: CI\non:\n  pull_request:\npermissions:\n  contents: read\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@{PINNED}\n"
        );
        let err = review_workflow_yaml(".github/workflows/ci.yml", &base, &cand)
            .expect_err("deleting job-level permissions block must be rejected");
        assert!(
            err.0.contains("job test permissions block was removed"),
            "unexpected error: {}",
            err.0
        );
    }

    #[test]
    fn run_command_with_timeout_kills_stalled_subprocess() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let start = Instant::now();
        let err = run_command_with_timeout(&mut cmd, None, Duration::from_millis(100))
            .expect_err("stalled command must time out");
        assert!(err.0.contains("timed out"), "unexpected error: {}", err.0);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "timeout took too long: {:?}",
            start.elapsed()
        );
    }
}
