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

// A cold app/list call can take 30s and the catalog can exceed 5,000
// entries. Bound both one JSON frame and the entire response stream.
const PROBE_TIMEOUT: Duration = Duration::from_secs(48);
const MAX_FRAME: u64 = 2 * 1024 * 1024;
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const PAGE_SIZE: u32 = 512;
const MAX_PAGES: u32 = 32;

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
            let grant = account.codex_grant().ok_or_else(|| {
                tracing::warn!("connector inventory requires a brokered account");
            })?;
            let login = self
                .broker
                .inventory_login(
                    namespace,
                    &account.id,
                    grant,
                    chrono::Utc::now().timestamp(),
                )
                .await
                .map_err(|_| tracing::warn!("connector inventory login unavailable"))?;
            run(Path::new("/usr/local/bin/codex"), &login)
                .await
                .inspect_err(|_| tracing::warn!("connector inventory probe failed"))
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
    let result = timeout(PROBE_TIMEOUT, inventory(output, input)).await;
    child.kill().await.map_err(|_| ())?;
    home.close().map_err(|_| ())?;
    result.map_err(|_| tracing::warn!("connector inventory app server timed out"))?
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
    let mut reader = BufReader::new(output.take(MAX_BYTES));
    let mut line = Vec::new();
    let mut apps = Apps::new();
    let mut cursor = None;
    for id in 0..=MAX_PAGES {
        let request = if id == 0 {
            // Otherwise each page can also emit the ENTIRE directory as a
            // notification. Only the correlated, paged replies are used.
            json!({"id":0,"method":"initialize","params":{
                "clientInfo":{"name":"buzz_inventory","version":env!("CARGO_PKG_VERSION")},
                "capabilities":{"optOutNotificationMethods":["app/list/updated"]}
            }})
        } else {
            json!({"id":id,"method":"app/list","params":{"cursor":cursor,"limit":PAGE_SIZE,"forceRefetch":id==1}})
        };
        input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .map_err(|_| ())?;
        let mut message = loop {
            line.clear();
            (&mut reader)
                .take(MAX_FRAME)
                .read_until(b'\n', &mut line)
                .await
                .map_err(|_| ())?;
            if line.last() != Some(&b'\n') {
                tracing::warn!("connector inventory stream ended or exceeded its byte limit");
                return Err(());
            }
            let value: Value = serde_json::from_slice(&line).map_err(|_| ())?;
            if value.get("id").is_none() && value.get("method").is_some() {
                continue;
            }
            if value["id"] != id || value.get("error").is_some() || !value["result"].is_object() {
                tracing::warn!(
                    "connector inventory app server rejected the request or sent an invalid reply"
                );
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
    tracing::warn!("connector inventory exceeded its page limit");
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
        assert_eq!(
            requests[0]["params"]["capabilities"]["optOutNotificationMethods"],
            json!(["app/list/updated"])
        );
        assert_eq!(requests[2]["params"]["limit"], PAGE_SIZE);
        assert_eq!(requests[3]["params"]["cursor"], "next");
    }

    #[tokio::test]
    async fn large_directory_finds_a_last_page_app_and_refuses_truncation() {
        let mut replies = String::from("{\"id\":0,\"result\":{}}\n");
        let other = json!({"name":"Other","isEnabled":true,"isAccessible":true,"description":"x".repeat(950)});
        for id in 1..=10 {
            let mut page = vec![other.clone(); PAGE_SIZE as usize];
            if id == 10 {
                page.last_mut().unwrap()["name"] = json!("DocuSign");
            }
            let cursor = (id < 10).then(|| id.to_string());
            let reply = json!({"id":id,"result":{"data":page,"nextCursor":cursor}});
            replies.push_str(&reply.to_string());
            replies.push('\n');
        }
        assert!(replies.len() > 4 * 1024 * 1024);
        assert_eq!(
            inventory(replies.as_bytes(), Vec::new()).await.unwrap(),
            Apps::from([App::DocuSign])
        );
        let truncated = &replies.as_bytes()[..replies.len() - 1];
        assert!(inventory(truncated, Vec::new()).await.is_err());
        let oversized = vec![b' '; MAX_FRAME as usize + 1];
        assert!(inventory(oversized.as_slice(), Vec::new()).await.is_err());
    }

    #[tokio::test]
    #[ignore = "uses the operator's signed-in local Codex CLI for a read-only directory check"]
    async fn local_codex_directory_fits_the_probe_limits() {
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
        assert!(matches!(result, Ok(Ok(_))));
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
