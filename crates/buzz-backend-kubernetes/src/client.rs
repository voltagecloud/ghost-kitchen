//! Cluster auth and client construction (spec §Cluster auth,
//! `docs/remote-agents.md:985-995`).
//!
//! Standard kubeconfig resolution (`$KUBECONFIG` → `~/.kube/config`).
//! `provider_config` carries `context` and `namespace` only — credentials
//! never transit config (I2, `:196-198`).

use kube::config::{ExecConfig, KubeConfigOptions, Kubeconfig};
use kube::{Client, Config};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Directories prepended to `PATH` when resolving kubeconfig `exec` plugins.
///
/// Kubeconfigs at Block near-universally authenticate through `exec`
/// credential plugins (`aws eks get-token`, `gke-gcloud-auth-plugin`) that
/// resolve via `PATH` — and this provider inherits a Finder-launched
/// desktop's minimal `PATH`, which contains none of the places those plugins
/// install to (`:989-994`).
const PATH_PREPEND: [&str; 2] = ["/opt/homebrew/bin", "/usr/local/bin"];

/// Compute the new `PATH` value: plugin directories first, inherited entries
/// after, in order. Pure so the ordering can be tested without mutating the
/// process's environment.
fn prepended_path(home: Option<&Path>, existing: &OsStr) -> Option<OsString> {
    let mut dirs: Vec<PathBuf> = PATH_PREPEND.iter().map(PathBuf::from).collect();
    if let Some(home) = home {
        dirs.push(home.join(".local/bin"));
    }
    // An empty inherited PATH splits into one empty entry, which POSIX
    // resolves as the current directory — a place a credential plugin should
    // never be looked up. Drop empties rather than propagate them.
    dirs.extend(std::env::split_paths(existing).filter(|p| !p.as_os_str().is_empty()));
    std::env::join_paths(dirs).ok()
}

/// Apply the expanded plugin search `PATH` directly onto each kubeconfig `exec`
/// authenticator instead of mutating the process-global `PATH` environment.
///
/// - If `exec.env` already declares `PATH`, preserve it verbatim so an explicit
///   kubeconfig `PATH` is never widened with fallback directories.
/// - Otherwise inject the expanded default `PATH` (standard plugin directories
///   prepended ahead of the inherited `PATH`).
/// - Leave bare `exec.command` names untouched so OS process spawning resolves
///   them against the child `PATH` with real per-user execute permission checks.
fn prepare_kubeconfig_exec_paths(
    kubeconfig: &mut Kubeconfig,
    home: Option<&Path>,
    existing_path: &OsStr,
) {
    let Some(default_joined) = prepended_path(home, existing_path) else {
        return;
    };
    let default_joined_str = default_joined.to_string_lossy().into_owned();
    for named in &mut kubeconfig.auth_infos {
        let Some(exec) = named.auth_info.as_mut().and_then(|a| a.exec.as_mut()) else {
            continue;
        };
        let env_list = exec.env.get_or_insert_with(Vec::new);
        let has_explicit_path = env_list
            .iter()
            .any(|entry| entry.get("name").map(String::as_str) == Some("PATH"));
        if !has_explicit_path {
            env_list.push(HashMap::from([
                ("name".to_owned(), "PATH".to_owned()),
                ("value".to_owned(), default_joined_str.clone()),
            ]));
        }
    }
}

/// Diagnostic hint for `explain()`: checks whether `command` exists on the
/// effective search path (an explicit `exec.env` `PATH` verbatim if present,
/// otherwise the expanded default `PATH`). Never used to rewrite or pin the
/// command executed by `kube-rs`.
fn resolves_on_path(command: &str, exec_env_path: Option<&str>) -> bool {
    let home = std::env::var_os("HOME");
    let existing = std::env::var_os("PATH").unwrap_or_default();
    let search = match exec_env_path {
        Some(explicit) => OsString::from(explicit),
        None => prepended_path(home.as_deref().map(Path::new), &existing).unwrap_or(existing),
    };
    if command.contains(std::path::MAIN_SEPARATOR) {
        return Path::new(command).is_file();
    }
    std::env::split_paths(&search)
        .filter(|dir| !dir.as_os_str().is_empty())
        .any(|dir| dir.join(command).is_file())
}

/// The exec plugin the selected context authenticates with, if any.
///
/// Read from the kubeconfig directly rather than from `Config`, which does not
/// expose it. A read failure yields `None`: this lookup exists only to improve
/// an error message, and must never be the thing that fails a deploy.
fn exec_plugin_for(context: Option<&str>) -> Option<ExecConfig> {
    let kubeconfig = Kubeconfig::read().ok()?;
    let context_name = context
        .map(str::to_string)
        .or_else(|| kubeconfig.current_context.clone())?;
    let user_name = kubeconfig
        .contexts
        .iter()
        .find(|c| c.name == context_name)
        .and_then(|c| c.context.as_ref())
        .and_then(|c| c.user.clone())?;
    kubeconfig
        .auth_infos
        .iter()
        .find(|a| a.name == user_name)
        .and_then(|a| a.auth_info.as_ref())
        .and_then(|a| a.exec.clone())
}

/// Turn a client-construction failure into an error a user can act on.
///
/// When the context authenticates through an exec plugin that is not on
/// `PATH`, that is almost always the cause, and the actionable fact is the
/// plugin's name — not a kube-rs error chain (`:994-995`).
fn explain(context: Option<&str>, error: &kube::Error) -> String {
    if let Some(exec) = exec_plugin_for(context) {
        if let Some(command) = exec.command {
            let exec_env_path = exec
                .env
                .as_ref()
                .and_then(|entries| {
                    entries
                        .iter()
                        .find(|entry| entry.get("name").map(String::as_str) == Some("PATH"))
                })
                .and_then(|entry| entry.get("value").map(String::as_str));
            if !resolves_on_path(&command, exec_env_path) {
                return format!(
                    "kubeconfig context {} authenticates with the credential plugin \
                     {command:?}, which is not on PATH. Install it or add its \
                     directory to PATH, then try again.",
                    context.unwrap_or("(current)")
                );
            }
        }
    }
    format!(
        "could not connect to the cluster using kubeconfig context {}: {error}",
        context.unwrap_or("(current)")
    )
}

/// Build a client for the selected context.
pub async fn connect(context: Option<&str>) -> Result<Client, String> {
    let options = KubeConfigOptions {
        context: context.map(str::to_string),
        ..Default::default()
    };
    let mut kubeconfig = Kubeconfig::read().map_err(|e| {
        format!(
            "could not load kubeconfig for context {}: {e}",
            context.unwrap_or("(current)")
        )
    })?;
    let home = std::env::var_os("HOME");
    let existing_path = std::env::var_os("PATH").unwrap_or_default();
    prepare_kubeconfig_exec_paths(
        &mut kubeconfig,
        home.as_ref().map(Path::new),
        &existing_path,
    );

    let config = Config::from_custom_kubeconfig(kubeconfig, &options)
        .await
        .map_err(|e| {
            // A named context that does not exist is a user typo, and the
            // kube-rs message for it is already specific.
            format!(
                "could not load kubeconfig for context {}: {e}",
                context.unwrap_or("(current)")
            )
        })?;

    Client::try_from(config).map_err(|e| explain(context, &e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The three plugin directories must end up ahead of the inherited PATH,
    /// or a Finder-launched desktop never finds `aws`/`gke-gcloud-auth-plugin`.
    /// Tested on the pure computation: mutating the process PATH here would
    /// race every other test in the binary.
    #[test]
    fn plugin_directories_are_prepended_in_order() {
        let joined = prepended_path(
            Some(Path::new("/tmp/fake-home")),
            std::ffi::OsStr::new("/inherited/bin:/usr/bin"),
        )
        .unwrap();
        let dirs: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        assert_eq!(
            dirs,
            [
                "/opt/homebrew/bin",
                "/usr/local/bin",
                "/tmp/fake-home/.local/bin",
                "/inherited/bin",
                "/usr/bin",
            ]
            .map(PathBuf::from)
        );
    }

    /// No `HOME` is not a failure — the two absolute directories still apply.
    #[test]
    fn missing_home_still_prepends_the_absolute_directories() {
        let joined = prepended_path(None, std::ffi::OsStr::new("/inherited/bin")).unwrap();
        let dirs: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        assert_eq!(
            dirs,
            ["/opt/homebrew/bin", "/usr/local/bin", "/inherited/bin"].map(PathBuf::from)
        );
    }

    /// An empty inherited PATH must not produce an empty entry, which the
    /// shell and `resolves_on_path` would both read as the cwd.
    #[test]
    fn empty_inherited_path_yields_no_empty_entry() {
        let joined = prepended_path(None, std::ffi::OsStr::new("")).unwrap();
        let dirs: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        assert_eq!(
            dirs,
            ["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from)
        );
    }

    #[test]
    fn resolves_absolute_paths_directly() {
        assert!(resolves_on_path("/bin/sh", None));
        assert!(!resolves_on_path("/nonexistent/plugin-binary", None));
    }

    fn write_script(path: &Path, output: &str, mode: u32) {
        std::fs::write(path, format!("#!/bin/sh\nprintf '%s' '{output}'\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = mode;
    }

    #[test]
    fn prepare_kubeconfig_injects_child_path_without_mutating_env_or_rewriting_bare_command() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join(".local/bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let plugin = bin_dir.join("fake-k8s-cred-plugin");
        write_script(&plugin, "from-local-bin", 0o755);

        let original_path = std::env::var_os("PATH");
        let exec: ExecConfig = serde_json::from_value(serde_json::json!({
            "command": "fake-k8s-cred-plugin"
        }))
        .unwrap();
        let mut kc = Kubeconfig {
            auth_infos: vec![kube::config::NamedAuthInfo {
                name: "user".into(),
                auth_info: Some(kube::config::AuthInfo {
                    exec: Some(exec),
                    ..Default::default()
                }),
            }],
            ..Default::default()
        };

        prepare_kubeconfig_exec_paths(&mut kc, Some(dir.path()), OsStr::new("/usr/bin"));

        assert_eq!(std::env::var_os("PATH"), original_path);
        let exec = kc.auth_infos[0]
            .auth_info
            .as_ref()
            .unwrap()
            .exec
            .as_ref()
            .unwrap();
        // Bare command stays bare so the OS searches child PATH with real permission checks.
        assert_eq!(exec.command.as_deref(), Some("fake-k8s-cred-plugin"));
        let injected_path = exec
            .env
            .as_ref()
            .unwrap()
            .iter()
            .find(|e| e.get("name").map(String::as_str) == Some("PATH"))
            .and_then(|e| e.get("value"))
            .expect("PATH injected into exec.env");
        assert!(injected_path.contains(bin_dir.to_str().unwrap()));
        assert!(injected_path.ends_with("/usr/bin"));

        #[cfg(unix)]
        {
            let output = std::process::Command::new(exec.command.as_deref().unwrap())
                .env("PATH", injected_path)
                .output()
                .expect("OS lookup against child PATH should execute plugin");
            assert!(output.status.success());
            assert_eq!(String::from_utf8_lossy(&output.stdout), "from-local-bin");
        }
    }

    #[test]
    fn prepare_kubeconfig_preserves_explicit_exec_env_path_precedence_over_inherited_path() {
        let dir = tempfile::tempdir().unwrap();
        let inherited_dir = dir.path().join("inherited-bin");
        let explicit_dir = dir.path().join("explicit-bin");
        std::fs::create_dir_all(&inherited_dir).unwrap();
        std::fs::create_dir_all(&explicit_dir).unwrap();
        write_script(&inherited_dir.join("my-cred-plugin"), "inherited", 0o755);
        write_script(&explicit_dir.join("my-cred-plugin"), "explicit", 0o755);

        let exec: ExecConfig = serde_json::from_value(serde_json::json!({
            "command": "my-cred-plugin",
            "env": [{ "name": "PATH", "value": explicit_dir.to_str().unwrap() }]
        }))
        .unwrap();
        let mut kc = Kubeconfig {
            auth_infos: vec![kube::config::NamedAuthInfo {
                name: "user".into(),
                auth_info: Some(kube::config::AuthInfo {
                    exec: Some(exec),
                    ..Default::default()
                }),
            }],
            ..Default::default()
        };

        prepare_kubeconfig_exec_paths(&mut kc, None, inherited_dir.as_os_str());

        let exec = kc.auth_infos[0]
            .auth_info
            .as_ref()
            .unwrap()
            .exec
            .as_ref()
            .unwrap();
        assert_eq!(exec.command.as_deref(), Some("my-cred-plugin"));
        let final_path = exec
            .env
            .as_ref()
            .unwrap()
            .iter()
            .find(|e| e.get("name").map(String::as_str) == Some("PATH"))
            .and_then(|e| e.get("value"))
            .unwrap();
        assert!(final_path.starts_with(explicit_dir.to_str().unwrap()));

        #[cfg(unix)]
        {
            let output = std::process::Command::new(exec.command.as_deref().unwrap())
                .env("PATH", final_path)
                .output()
                .expect("OS lookup against explicit child PATH should execute explicit plugin");
            assert!(output.status.success());
            assert_eq!(String::from_utf8_lossy(&output.stdout), "explicit");
        }
    }

    #[cfg(unix)]
    #[test]
    fn os_child_path_lookup_skips_unrunnable_first_match_and_runs_later_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let first_dir = dir.path().join("first");
        let second_dir = dir.path().join("second");
        std::fs::create_dir_all(&first_dir).unwrap();
        std::fs::create_dir_all(&second_dir).unwrap();
        // Executable only by "other" (not owner) and plain non-executable both
        // fail EACCES when executed by owner; leaving the command bare lets
        // execvpe skip it and run the runnable binary in `second_dir`.
        write_script(&first_dir.join("cred-helper"), "first", 0o601);
        write_script(&second_dir.join("cred-helper"), "second", 0o755);

        let joined = std::env::join_paths([&first_dir, &second_dir]).unwrap();
        let exec: ExecConfig = serde_json::from_value(serde_json::json!({
            "command": "cred-helper",
            "env": [{ "name": "PATH", "value": joined.to_string_lossy() }]
        }))
        .unwrap();
        let mut kc = Kubeconfig {
            auth_infos: vec![kube::config::NamedAuthInfo {
                name: "user".into(),
                auth_info: Some(kube::config::AuthInfo {
                    exec: Some(exec),
                    ..Default::default()
                }),
            }],
            ..Default::default()
        };

        prepare_kubeconfig_exec_paths(&mut kc, None, OsStr::new("/usr/bin"));
        let exec = kc.auth_infos[0]
            .auth_info
            .as_ref()
            .unwrap()
            .exec
            .as_ref()
            .unwrap();
        assert_eq!(exec.command.as_deref(), Some("cred-helper"));
        let final_path = exec
            .env
            .as_ref()
            .unwrap()
            .iter()
            .find(|e| e.get("name").map(String::as_str) == Some("PATH"))
            .and_then(|e| e.get("value"))
            .unwrap();

        let output = std::process::Command::new(exec.command.as_deref().unwrap())
            .env("PATH", final_path)
            .output()
            .expect("OS exec should skip unrunnable first match and run second");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "second");
    }

    #[cfg(unix)]
    #[test]
    fn prepare_kubeconfig_preserves_explicit_exec_env_path_verbatim_without_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let explicit_dir = dir.path().join("explicit-empty");
        let fallback_dir = dir.path().join(".local/bin");
        std::fs::create_dir_all(&explicit_dir).unwrap();
        std::fs::create_dir_all(&fallback_dir).unwrap();
        // Plugin exists ONLY in the fallback `~/.local/bin` dir, NOT in explicit PATH.
        write_script(
            &fallback_dir.join("fallback-only-plugin"),
            "fallback",
            0o755,
        );

        let exec: ExecConfig = serde_json::from_value(serde_json::json!({
            "command": "fallback-only-plugin",
            "env": [{ "name": "PATH", "value": explicit_dir.to_str().unwrap() }]
        }))
        .unwrap();
        let mut kc = Kubeconfig {
            auth_infos: vec![kube::config::NamedAuthInfo {
                name: "user".into(),
                auth_info: Some(kube::config::AuthInfo {
                    exec: Some(exec),
                    ..Default::default()
                }),
            }],
            ..Default::default()
        };

        prepare_kubeconfig_exec_paths(&mut kc, Some(dir.path()), fallback_dir.as_os_str());
        let exec = kc.auth_infos[0]
            .auth_info
            .as_ref()
            .unwrap()
            .exec
            .as_ref()
            .unwrap();
        let final_path = exec
            .env
            .as_ref()
            .unwrap()
            .iter()
            .find(|e| e.get("name").map(String::as_str) == Some("PATH"))
            .and_then(|e| e.get("value"))
            .unwrap();
        assert_eq!(final_path, explicit_dir.to_str().unwrap());
        assert!(!resolves_on_path("fallback-only-plugin", Some(final_path)));

        let err = std::process::Command::new(exec.command.as_deref().unwrap())
            .env("PATH", final_path)
            .output()
            .expect_err("explicit PATH must not widen to fallback directories");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }
}
