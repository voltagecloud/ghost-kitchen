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

use super::{App, Apps, Inventory};
use crate::{codex_broker_k8s::WorkAccountCodexBroker, codex_login::Tokens, work_accounts::Stored};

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
    fn list<'a>(
        &'a self,
        namespace: &'a str,
        account: &'a Stored,
    ) -> BoxFuture<'a, Result<Apps, ()>> {
        Box::pin(async move {
            let _permit = self.slots.acquire().await.map_err(|_| ())?;
            let grant = account.codex_grant().ok_or(())?;
            let login = self
                .broker
                .inventory_login(
                    namespace,
                    &account.id,
                    grant,
                    chrono::Utc::now().timestamp(),
                )
                .await
                .map_err(|_| ())?;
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

async fn run(binary: &Path, login: &Tokens) -> Result<Apps, ()> {
    let home = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .prefix("buzz-apps-")
        .tempdir_in("/dev/shm")
        .map_err(|_| ())?;
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(home.path().join("auth.json"))
            .map_err(|_| ())?;
        serde_json::to_writer(
            &mut file,
            &Auth {
                auth_mode: "chatgpt",
                tokens: login,
                last_refresh: chrono::Utc::now().to_rfc3339(),
            },
        )
        .map_err(|_| ())?;
        file.flush().map_err(|_| ())?;
    }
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
        .map_err(|_| ())?;
    let output = child.stdout.take().ok_or(())?;
    let input = child.stdin.take().ok_or(())?;
    let result = timeout(Duration::from_secs(8), inventory(output, input)).await;
    child.kill().await.map_err(|_| ())?;
    home.close().map_err(|_| ())?;
    result.map_err(|_| ())?
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    data: Vec<Item>,
    next_cursor: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    name: String,
    is_accessible: bool,
    is_enabled: bool,
}

async fn inventory(
    output: impl AsyncRead + Unpin,
    mut input: impl AsyncWrite + Unpin,
) -> Result<Apps, ()> {
    // Both notifications and replies count against the common byte cap.
    let mut lines = BufReader::new(output.take(4 * 1024 * 1024)).lines();
    let mut apps = Apps::new();
    let mut cursor = None;
    for id in 0..=16 {
        let request = if id == 0 {
            json!({"id":0,"method":"initialize","params":{"clientInfo":{"name":"buzz_inventory","version":env!("CARGO_PKG_VERSION")}}})
        } else {
            json!({"id":id,"method":"app/list","params":{"cursor":cursor,"limit":100,"forceRefetch":id==1}})
        };
        input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .map_err(|_| ())?;
        let mut message = loop {
            let line = lines.next_line().await.map_err(|_| ())?.ok_or(())?;
            let value: Value = serde_json::from_str(&line).map_err(|_| ())?;
            if value.get("id").is_none() && value.get("method").is_some() {
                continue;
            }
            if value["id"] != id || value.get("error").is_some() || !value["result"].is_object() {
                return Err(());
            }
            break value;
        };
        if id == 0 {
            input
                .write_all(b"{\"method\":\"initialized\"}\n")
                .await
                .map_err(|_| ())?;
            continue;
        }
        let page: Page = serde_json::from_value(message["result"].take()).map_err(|_| ())?;
        apps.extend(
            page.data
                .into_iter()
                .filter(|item| item.is_accessible && item.is_enabled)
                .filter_map(|item| App::named(&item.name)),
        );
        cursor = page.next_cursor;
        if cursor.is_none() {
            return Ok(apps);
        }
    }
    Err(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lists_accessible_enabled_apps_across_pages_and_sends_no_tool_calls() {
        let responses = r#"{"id":0,"result":{}}
{"method":"app/list/updated","params":{}}
{"id":1,"result":{"data":[{"name":"Slack","isAccessible":false,"isEnabled":true},{"name":"Google Drive","isAccessible":true,"isEnabled":false},{"name":"Gmail","isAccessible":true,"isEnabled":true}],"nextCursor":"next"}}
{"id":2,"result":{"data":[{"name":"HubSpot","isAccessible":true,"isEnabled":true}],"nextCursor":null}}
"#;
        let mut sent = Vec::new();
        let apps = inventory(responses.as_bytes(), &mut sent).await.unwrap();
        assert_eq!(apps, Apps::from([App::Gmail, App::HubSpot]));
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
            ["initialize", "initialized", "app/list", "app/list"]
        );
        assert_eq!(requests[2]["params"]["forceRefetch"], true);
        assert_eq!(requests[3]["params"]["cursor"], "next");
    }

    #[tokio::test]
    async fn partial_or_malformed_inventories_are_unknown() {
        for response in [
            r#"{"id":1,"error":{"message":"private"}}"#,
            r#"{"id":1,"result":{"data":[{"name":"Gmail"}]}}"#,
            r#"{"id":1,"result":{"data":[{"name":"Gmail","isAccessible":true,"isEnabled":true}],"nextCursor":"more"}}"#,
            r#"{"id":5,"result":{"data":[]}}"#,
        ] {
            let messages = format!("{{\"id\":0,\"result\":{{}}}}\n{response}\n");
            assert_eq!(inventory(messages.as_bytes(), Vec::new()).await, Err(()));
        }
    }
}
