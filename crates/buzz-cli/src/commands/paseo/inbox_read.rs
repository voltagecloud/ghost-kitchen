//! One bounded, encrypted gateway app-data blob per owner.
use super::*;
use nostr::nips::nip44;
use nostr::{EventBuilder, Kind, Tag};
const READ_RETENTION_SECS: u64 = 604800;
pub(super) type Reads = std::collections::BTreeMap<String, u64>;
fn slot(owner: PublicKey) -> String {
    format!("paseo-inbox:{owner}")
}
pub(super) async fn load(client: &BuzzClient, owner: PublicKey) -> Result<Reads, CliError> {
    let heads = events(
        client,
        json!({"kinds":[KIND_READ_STATE],"authors":[client.keys().public_key()],"#d":[slot(owner)]}),
    )
    .await?;
    let head = heads
        .iter()
        .filter(|e| {
            e.pubkey == client.keys().public_key()
                && tag_value(e, "d") == Some(slot(owner).as_str())
        })
        .max_by_key(|e| (e.created_at, std::cmp::Reverse(e.id)));
    let Some(head) = head else {
        return Ok(Reads::new());
    };
    let decoded = nip44::decrypt(
        client.keys().secret_key(),
        &client.keys().public_key(),
        &head.content,
    )
    .map_err(|e| e.to_string())
    .and_then(|plain| serde_json::from_str::<Reads>(&plain).map_err(|e| e.to_string()));
    let reads = match decoded {
        Ok(reads) => reads,
        Err(_) => {
            use std::io::Write;
            let _ = writeln!(std::io::stderr().lock(), "warning: invalid inbox read state; treating all threads as unread; the next successful inbox read will replace it");
            return Ok(Reads::new());
        }
    };
    if reads.len() > 500 {
        return Err(CliError::Other(
            "inbox read state exceeds 500 entries".into(),
        ));
    }
    Ok(reads)
}
pub(super) async fn mark(
    client: &BuzzClient,
    owner: PublicKey,
    thread: EventId,
) -> Result<Value, CliError> {
    let _guard = writer_lock(client, owner).await?;
    let channels = scope(client, owner).await?.channels;
    if channels.is_empty() {
        return Err(CliError::Usage("owner has no workspace channels".into()));
    }
    let roots = events(client, json!({"kinds":[9],"ids":[thread],"#h":channels})).await?;
    let root = roots
        .first()
        .ok_or_else(|| CliError::Usage("thread not found in owner's workspace channels".into()))?;
    if buzz_core::nip10::parse_thread_markers(&root.tags)
        .resolve()
        .is_some()
    {
        return Err(CliError::Usage("read requires a thread root".into()));
    }
    let channel = tag_value(root, "h")
        .filter(|c| channels.iter().any(|v| v == c))
        .ok_or_else(|| CliError::Other("thread has no workspace channel".into()))?;
    for attempt in 0..2 {
        let mut reads = load(client, owner).await?;
        let now = Timestamp::now().as_secs();
        reads.retain(|_, time| *time >= now.saturating_sub(READ_RETENTION_SECS));
        reads.insert(format!("{channel}/{thread}"), now);
        while reads.len() > 500 {
            if let Some(old) = reads
                .iter()
                .min_by_key(|(_, t)| **t)
                .map(|(k, _)| k.clone())
            {
                reads.remove(&old);
            }
        }
        let plain = serde_json::to_string(&reads).map_err(|e| CliError::Other(e.to_string()))?;
        let encrypted = nip44::encrypt(
            client.keys().secret_key(),
            &client.keys().public_key(),
            plain,
            nip44::Version::V2,
        )
        .map_err(|e| CliError::Other(e.to_string()))?;
        let tag = Tag::parse(["d".to_owned(), slot(owner)])
            .map_err(|e| CliError::Other(e.to_string()))?;
        let marker = client.sign_event(
            EventBuilder::new(Kind::Custom(KIND_READ_STATE as u16), encrypted).tags([tag]),
        )?;
        let result = client.submit_event(marker).await.and_then(|raw| {
            crate::commands::parse_write_response(&raw, "read marker superseded; retry")
        });
        match result {
            Err(CliError::Conflict(_)) if attempt == 0 => {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            other => {
                return serde_json::from_str(&other?).map_err(|e| CliError::Other(e.to_string()))
            }
        }
    }
    Err(CliError::Conflict(
        "read marker superseded after retry".into(),
    ))
}

/// Serialize writers sharing the gateway's local configuration directory.
async fn writer_lock(client: &BuzzClient, owner: PublicKey) -> Result<std::fs::File, CliError> {
    let directory = dirs::config_dir()
        .ok_or_else(|| CliError::Other("no gateway configuration directory".into()))?
        .join("buzz/paseo-inbox-locks");
    std::fs::create_dir_all(&directory).map_err(|e| CliError::Other(e.to_string()))?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(format!("{}-{owner}.lock", client.keys().public_key())))
        .map_err(|e| CliError::Other(e.to_string()))?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await
            }
            Err(error) => {
                return Err(CliError::Other(format!(
                    "inbox writer lock unavailable: {error}"
                )))
            }
        }
    }
}
