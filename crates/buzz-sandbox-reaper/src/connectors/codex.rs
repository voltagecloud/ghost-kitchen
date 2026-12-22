//! Pinned CLI, stdio only, no model thread and no tool calls. A private
//! in-memory home per probe prevents cross-account caches and inherited config.
use std::{
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::Command,
    sync::Semaphore,
    time::timeout,
};

use super::{App, Catalog, Inventory, Probe, ProbeError, State};
use crate::{codex_broker_k8s::WorkAccountCodexBroker, codex_login::Tokens, work_accounts::Stored};

// Bound both individual frames and the stream including notifications.
const PROBE_TIMEOUT: Duration = Duration::from_secs(48);
const MAX_FRAME: u64 = 2 * 1024 * 1024;
const MAX_BYTES: u64 = 16 * 1024 * 1024;

pub(super) struct Codex {
    broker: Arc<WorkAccountCodexBroker>,
    slots: Semaphore,
}

impl Codex {
    pub(super) fn new(broker: Arc<WorkAccountCodexBroker>) -> Self {
        Self {
            broker,
            slots: Semaphore::new(1),
        }
    }
}

impl Inventory for Codex {
    fn list<'a>(&'a self, namespace: &'a str, account: &'a Stored) -> BoxFuture<'a, Probe> {
        Box::pin(async move {
            let _permit = self.slots.acquire().await.map_err(|_| ProbeError::Server)?;
            let grant = account.codex_grant().ok_or(ProbeError::Login)?;
            let login = self
                .broker
                .inventory_login(
                    namespace,
                    &account.id,
                    grant,
                    chrono::Utc::now().timestamp(),
                )
                .await
                .map_err(|_| ProbeError::Login)?;
            run(Path::new("/usr/local/bin/codex"), &login).await
        })
    }
}

#[derive(Serialize)]
struct Auth<'a> {
    auth_mode: &'static str,
    tokens: &'a Tokens,
    last_refresh: String,
}

async fn run(binary: &Path, login: &Tokens) -> Probe {
    let auth_bytes = zeroize::Zeroizing::new(
        serde_json::to_vec(&Auth {
            auth_mode: "chatgpt",
            tokens: login,
            last_refresh: chrono::Utc::now().to_rfc3339(),
        })
        .map_err(|_| ProbeError::Server)?,
    );
    let home = tokio::task::spawn_blocking(move || -> std::io::Result<tempfile::TempDir> {
        let home = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .prefix("buzz-apps-")
            .tempdir_in("/dev/shm")?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(home.path().join("auth.json"))?;
        file.write_all(&auth_bytes)?;
        file.flush()?;
        Ok(home)
    })
    .await
    .map_err(|_| ProbeError::Server)?
    .map_err(|_| ProbeError::Server)?;
    let mut child = Command::new(binary)
        .args(["app-server", "--listen", "stdio://"])
        .env_clear()
        .env("HOME", home.path())
        .env("CODEX_HOME", home.path())
        .env("TMPDIR", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| ProbeError::Server)?;
    let output = child.stdout.take().ok_or(ProbeError::Server)?;
    let input = child.stdin.take().ok_or(ProbeError::Server)?;
    let result = timeout(PROBE_TIMEOUT, inventory(output, input)).await;
    let kill = child.kill().await;
    let close = tokio::task::spawn_blocking(move || home.close()).await;
    kill.map_err(|_| ProbeError::Server)?;
    close
        .map_err(|_| ProbeError::Server)?
        .map_err(|_| ProbeError::Server)?;
    result.map_err(|_| ProbeError::Timeout)?
}

#[derive(Deserialize)]
struct Installed {
    apps: Vec<Item>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    id: String,
    runtime_name: Option<String>,
    enabled: bool,
    callable: bool,
}

impl Item {
    fn app(&self) -> Option<App> {
        // The runtime name is optional. These are app_ids from the official
        // Codex plugin manifests, not plugin slugs or marketplace titles.
        match self.id.as_str() {
            "connector_2128aebfecb84f64a069897515042a44" => Some(App::Gmail),
            "connector_5f3c8c41a1e54ad7a76272c89e2554fa" => Some(App::GoogleDrive),
            "asdk_app_69a1d78e929881919bba0dbda1f6436d" => Some(App::Slack),
            "asdk_app_6a025f63da4081918e377c25a7481614" => Some(App::Grain),
            "asdk_app_69fcc3b7582c81918df4ffae40cb7204" => Some(App::DocuSign),
            "asdk_app_697acb8e53d88191bf7a79e62012ae14" => Some(App::HubSpot),
            _ => App::named(self.runtime_name.as_deref()?),
        }
    }

    fn state(&self) -> State {
        if !self.enabled {
            State::Disabled
        } else if !self.callable {
            State::NoCallableTool
        } else {
            State::Ready
        }
    }
}

#[derive(Default)]
struct RpcFrame<'a> {
    id: Option<&'a serde_json::value::RawValue>,
    method: bool,
    error: bool,
    result: Option<&'a serde_json::value::RawValue>,
}

struct BorrowedKey<'de>(std::borrow::Cow<'de, str>);

impl<'de> Deserialize<'de> for BorrowedKey<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = BorrowedKey<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object key")
            }
            fn visit_borrowed_str<E: serde::de::Error>(
                self,
                v: &'de str,
            ) -> Result<Self::Value, E> {
                Ok(BorrowedKey(std::borrow::Cow::Borrowed(v)))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(BorrowedKey(std::borrow::Cow::Owned(v.to_owned())))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(BorrowedKey(std::borrow::Cow::Owned(v)))
            }
        }
        deserializer.deserialize_str(Visitor)
    }
}

impl<'de: 'a, 'a> Deserialize<'de> for RpcFrame<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = RpcFrame<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON-RPC object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut frame = RpcFrame::default();
                while let Some(key) = map.next_key::<BorrowedKey<'de>>()? {
                    match key.0.as_ref() {
                        "id" => {
                            frame.id = Some(map.next_value::<&'de serde_json::value::RawValue>()?);
                        }
                        "method" => {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                            frame.method = true;
                        }
                        "error" => {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                            frame.error = true;
                        }
                        "result" => {
                            frame.result =
                                Some(map.next_value::<&'de serde_json::value::RawValue>()?);
                        }
                        _ => {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(frame)
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

enum RpcExpect {
    Ignore,
    Installed,
}

enum RpcReply {
    Ignored,
    Installed(Installed),
}

async fn rpc_call(
    reader: &mut BufReader<tokio::io::Take<impl AsyncRead + Unpin>>,
    input: &mut (impl AsyncWrite + Unpin),
    line: &mut Vec<u8>,
    id: u32,
    method: &str,
    params: Value,
    expect: RpcExpect,
) -> Result<RpcReply, ProbeError> {
    let request = json!({"id":id,"method":method,"params":params});
    input
        .write_all(format!("{request}\n").as_bytes())
        .await
        .map_err(|_| ProbeError::Server)?;
    loop {
        line.clear();
        (&mut *reader)
            .take(MAX_FRAME)
            .read_until(b'\n', line)
            .await
            .map_err(|_| ProbeError::Server)?;
        if line.last() != Some(&b'\n') {
            return Err(ProbeError::InvalidReply);
        }
        // Scope borrowed `RpcFrame<'_>` strictly before any `.await` so the
        // future never holds a borrowed slice across suspend points.
        let parsed = {
            let frame: RpcFrame<'_> =
                serde_json::from_slice(line).map_err(|_| ProbeError::InvalidReply)?;
            if frame.id.is_none() && frame.method {
                None
            } else {
                let frame_id = frame
                    .id
                    .and_then(|raw| serde_json::from_str::<u32>(raw.get()).ok());
                if frame_id != Some(id) {
                    return Err(ProbeError::InvalidReply);
                }
                if frame.error {
                    return Err(if id == 1 {
                        ProbeError::Refresh
                    } else {
                        ProbeError::Server
                    });
                }
                let Some(result) = frame
                    .result
                    .map(serde_json::value::RawValue::get)
                    .filter(|raw| raw.trim_start().starts_with('{'))
                else {
                    return Err(ProbeError::InvalidReply);
                };
                let reply = match expect {
                    RpcExpect::Ignore => RpcReply::Ignored,
                    RpcExpect::Installed => RpcReply::Installed(
                        serde_json::from_str(result).map_err(|_| ProbeError::InvalidReply)?,
                    ),
                };
                Some(reply)
            }
        };
        let Some(parsed) = parsed else {
            continue;
        };
        if id == 0 {
            input
                .write_all(b"{\"method\":\"initialized\"}\n")
                .await
                .map_err(|_| ProbeError::Server)?;
        }
        return Ok(parsed);
    }
}

async fn inventory(output: impl AsyncRead + Unpin, mut input: impl AsyncWrite + Unpin) -> Probe {
    let mut reader = BufReader::new(output.take(MAX_BYTES));
    let mut line = Vec::new();
    rpc_call(
        &mut reader,
        &mut input,
        &mut line,
        0,
        "initialize",
        json!({"clientInfo":{"name":"buzz_inventory","version":env!("CARGO_PKG_VERSION")}}),
        RpcExpect::Ignore,
    )
    .await?;
    // A directory entry is not evidence of a callable tool. Ask the
    // worker's pinned CLI to refresh the hosted runtime without a thread.
    let RpcReply::Installed(installed) = rpc_call(
        &mut reader,
        &mut input,
        &mut line,
        1,
        "app/installed",
        json!({"forceRefresh":true}),
        RpcExpect::Installed,
    )
    .await?
    else {
        return Err(ProbeError::InvalidReply);
    };
    let mut apps = Catalog::new();
    for item in installed.apps {
        if let Some(app) = item.app() {
            let state = item.state();
            let prior = apps.entry(app).or_insert(state);
            *prior = (*prior).max(state);
        }
    }
    Ok(apps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn refreshes_only_installed_tools_and_matches_optional_runtime_names() {
        let items = json!([
            {"id":"asdk_app_6a025f63da4081918e377c25a7481614","runtimeName":null,"enabled":true,"callable":true},
            {"id":"asdk_app_69fcc3b7582c81918df4ffae40cb7204","runtimeName":"Docusign eSignature","enabled":true,"callable":true},
            {"id":"other","runtimeName":"Adzviser HubSpot","enabled":true,"callable":true},
            {"id":"workspace","runtimeName":"Slack","enabled":true,"callable":false},
            {"id":"drive","runtimeName":"Google Drive","enabled":false,"callable":false},
            {"id":"gmail","runtimeName":"Gmail","enabled":true,"callable":true}
        ]);
        let responses = format!(
            r#"{{"id":0,"result":{{}}}}
{{"method":"notification","params":{{}}}}
{{"id":1,"result":{{"apps":{items}}}}}
"#
        );
        let mut sent = Vec::new();
        let apps = inventory(responses.as_bytes(), &mut sent).await.unwrap();
        assert_eq!(
            apps,
            Catalog::from([
                (App::Grain, State::Ready),
                (App::DocuSign, State::Ready),
                (App::Gmail, State::Ready),
                (App::Slack, State::NoCallableTool),
                (App::GoogleDrive, State::Disabled),
            ])
        );
        let text = String::from_utf8(sent).unwrap();
        let requests: Vec<Value> = text
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(
            requests
                .iter()
                .map(|r| r["method"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["initialize", "initialized", "app/installed"]
        );
        assert_eq!(requests[2]["params"]["forceRefresh"], true);
    }

    #[tokio::test]
    async fn invalid_or_failed_refresh_never_returns_a_partial_inventory() {
        for (response, expected) in [
            (
                r#"{"id":1,"error":{"message":"private"}}"#,
                ProbeError::Refresh,
            ),
            (
                r#"{"id":1,"result":{"apps":[{"id":"a","enabled":true,"runtimeName":"Gmail"}]}}"#,
                ProbeError::InvalidReply,
            ),
            (r#"{"id":5,"result":{"apps":[]}}"#, ProbeError::InvalidReply),
            (r#"{"id":1,"result":{"apps":["#, ProbeError::InvalidReply),
        ] {
            let messages = format!("{{\"id\":0,\"result\":{{}}}}\n{response}\n");
            assert_eq!(
                inventory(messages.as_bytes(), Vec::new()).await,
                Err(expected)
            );
        }
        let oversized = vec![b' '; MAX_FRAME as usize + 1];
        assert_eq!(
            inventory(oversized.as_slice(), Vec::new()).await,
            Err(ProbeError::InvalidReply)
        );
    }

    #[tokio::test]
    #[ignore = "uses the operator's signed-in local Codex CLI for a read-only installed tools check"]
    async fn local_codex_installed_tools_refresh() {
        let scratch = tempfile::tempdir().unwrap();
        let mut child = Command::new("codex")
            .args(["app-server", "--listen", "stdio://"])
            .current_dir(scratch.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let output = child.stdout.take().unwrap();
        let input = child.stdin.take().unwrap();
        let result = timeout(PROBE_TIMEOUT, inventory(output, input)).await;
        child.kill().await.unwrap();
        assert!(matches!(result, Ok(Ok(_))), "{result:?}");
    }
}
