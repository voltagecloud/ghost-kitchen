//! Workspace routing for new thread roots and `session/list` placement
//! (`PLANS/PASEO_WORKSPACES_DESIGN.md`, section 4.5).
//!
//! A workspace is an owner-signed `kind:30621` project with a Paseo marker,
//! which the daemon materializes as `$HOME/workspaces/<directory>`. A
//! session's working directory selects its workspace, and the workspace
//! selects the channel its thread roots post in. A root created in a
//! workspace carries [`WORKSPACE_TAG`], so a replaced daemon places it again.
//! Other working directories post in the legacy `--channel`, when the bridge
//! has one.
//!
//! The parser, the validation rules, and the directory names come from the
//! shared module that `buzz paseo workspace list` uses, so the bridge and
//! the daemon accept the same workspaces.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use nostr::{Event, PublicKey};
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::time::Instant;
use uuid::Uuid;

use super::bridge::BridgeRelay;
use super::frames::Scope;
use super::projects;
use crate::commands::paseo::shared_workspaces;
use crate::commands::paseo::workspaces::{self as shared, Selection};
use crate::error::CliError;

/// Thread root tag naming the workspace (its `d` value) the session started in.
pub(crate) const WORKSPACE_TAG: &str = "paseo-workspace";
/// The daemon directory that holds one directory per workspace.
const WORKSPACES_DIR: &str = "workspaces";
/// Deadline of one workspace lookup, including the channel metadata read.
const LOOKUP_DEADLINE: Duration = Duration::from_secs(10);
/// How long listing and placement reuse a lookup, aged from its start.
const REUSE: Duration = Duration::from_secs(30);
/// Events per page of a workspace read.
const PAGE: usize = 100;
/// Channels per metadata read, as `workspaces::load` chunks them.
const METADATA_CHUNK: usize = 256;

/// Where a new thread root posts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Route {
    pub channel: Uuid,
    /// The workspace's `d` value, recorded on the root as [`WORKSPACE_TAG`].
    pub workspace: Option<String>,
}

/// The `$HOME/workspaces/<directory>` that a client working directory lies
/// in, after lexical normalization and without resolving links.
/// `$HOME/workspaces` itself is in no workspace, and neither is a shared
/// clone under `$HOME/code` that a workspace names as a source.
pub(crate) fn directory_of_cwd(home: &Path, cwd: &str) -> Option<String> {
    let cwd = projects::normalise(Path::new(cwd))?;
    let rest = cwd.strip_prefix(home.join(WORKSPACES_DIR)).ok()?;
    match rest.components().next()? {
        std::path::Component::Normal(name) => name.to_str().map(str::to_owned),
        _ => None,
    }
}

/// The daemon path of a workspace directory name.
pub(crate) fn path_of(home: &Path, directory: &str) -> PathBuf {
    home.join(WORKSPACES_DIR).join(directory)
}

/// The route of a new thread root when it needs no relay read: a working
/// directory outside every workspace posts in the legacy channel. `None`
/// means [`resolve`] must decide.
pub(crate) fn immediate(scope: &Scope, cwd: Option<&str>) -> Option<Route> {
    let in_workspace = cwd.is_some_and(|cwd| directory_of_cwd(&scope.home, cwd).is_some());
    let channel = scope.channel.filter(|_| !in_workspace)?;
    Some(Route {
        channel,
        workspace: None,
    })
}

/// The route of a new thread root from the session's working directory,
/// with a fresh workspace lookup. Errors are retryable or name the fix, and
/// a workspace session never falls back to the legacy channel.
pub(crate) async fn resolve<R: BridgeRelay>(
    relay: &R,
    scope: &Scope,
    cache: &Cache,
    cwd: Option<&str>,
) -> Result<Route, CliError> {
    if let Some(route) = immediate(scope, cwd) {
        return Ok(route);
    }
    let Some(directory) = cwd.and_then(|cwd| directory_of_cwd(&scope.home, cwd)) else {
        return Err(no_channel(relay, scope, cache, cwd).await);
    };
    if directory.starts_with('@') {
        let selection = cache.fresh(relay, scope.owner, Lookup::All).await?;
        // A shared channel routes by its directory alone, only while it is
        // currently shared; teammates' records carry no say in the route.
        let Some(shared_channel) = shared_workspaces::channel_of_directory(&directory)
            .and_then(|channel| selection.shared.iter().find(|s| s.channel == channel))
        else {
            return Err(CliError::Other(format!(
                "{} is not a currently shared channel: you left it, it is archived, or no member binds it to a workspace. Nothing was posted.",
                path_of(&scope.home, &directory).display()
            )));
        };
        require_members(relay, scope, shared_channel.channel, &directory).await?;
        return Ok(Route {
            channel: shared_channel.channel,
            workspace: None,
        });
    }
    // An owned directory never routes to a teammate's channel. Keep the
    // shared roster and project scans out of its lookup deadline.
    let selection = cache.fresh(relay, scope.owner, Lookup::Owned).await?;
    let Some(workspace) = selection
        .workspaces
        .iter()
        .find(|workspace| workspace.directory == directory)
    else {
        return Err(CliError::Other(format!(
            "{} is not an active Paseo workspace: it was deleted, replaced, or skipped as invalid (see `buzz paseo workspace list`). Nothing was posted.",
            path_of(&scope.home, &directory).display()
        )));
    };
    require_members(
        relay,
        scope,
        workspace.channel,
        &format!("workspace {}", workspace.slug),
    )
    .await?;
    Ok(Route {
        channel: workspace.channel,
        workspace: Some(workspace.slug.clone()),
    })
}

/// The error for a working directory outside every workspace when the
/// bridge has no legacy channel. It names the workspace directories whose
/// sources include the directory's GitHub project, when a recent lookup has
/// them.
async fn no_channel<R: BridgeRelay>(
    relay: &R,
    scope: &Scope,
    cache: &Cache,
    cwd: Option<&str>,
) -> CliError {
    let shown = cwd.unwrap_or("this directory");
    let mut message = format!(
        "{shown} is not in a Paseo workspace, and this provider has no legacy --channel, so nothing was posted. Create a workspace with `buzz paseo workspace create`"
    );
    let project = cwd.and_then(|cwd| projects::project_of_cwd(&scope.home, cwd));
    if let Some(project) = project {
        let linked: Vec<String> = match cache.recent(relay, scope.owner).await {
            Ok(selection) => selection
                .workspaces
                .iter()
                .filter(|workspace| {
                    workspace.sources.iter().any(|source| {
                        source
                            .strip_prefix("https://github.com/")
                            .is_some_and(|repo| repo.eq_ignore_ascii_case(&project))
                    })
                })
                .map(|workspace| {
                    path_of(&scope.home, &workspace.directory)
                        .display()
                        .to_string()
                })
                .collect(),
            Err(error) => {
                eprintln!("acp-bridge: workspace lookup for {project} failed: {error}");
                Vec::new()
            }
        };
        if !linked.is_empty() {
            message.push_str(&format!(
                ", or start the session in a workspace whose sources include {project}: {}",
                linked.join(", ")
            ));
        }
    }
    message.push('.');
    CliError::Other(message)
}

/// Refuse a channel the owner, the bridge signer, or the driven agent (when
/// there is one) cannot post in, from one strong read of the relay-signed
/// roster. A guest may read but not post. `what` names the destination.
pub(super) async fn require_members<R: BridgeRelay>(
    relay: &R,
    scope: &Scope,
    channel: Uuid,
    what: &str,
) -> Result<(), CliError> {
    let lookup = async {
        let relay_key = relay.relay_identity().await?;
        let rosters = relay
            .query(json!({
                "kinds": [buzz_core::kind::KIND_NIP29_GROUP_MEMBERS],
                "authors": [relay_key.to_hex()],
                "#d": [channel.to_string()],
                "limit": 2,
                "consistency": "strong",
            }))
            .await?;
        if rosters.len() > 1 {
            return Err(CliError::Other(format!(
                "ambiguous membership of channel {channel}; retry"
            )));
        }
        Ok((relay_key, rosters.into_iter().next()))
    };
    let (relay_key, roster) = tokio::time::timeout(LOOKUP_DEADLINE, lookup)
        .await
        .unwrap_or_else(|_| {
            Err(CliError::Other(format!(
                "membership lookup of channel {channel} timed out; retry"
            )))
        })?;
    let (missing, read_only) = posting_gaps(roster.as_ref(), relay_key, scope, channel);
    if missing.is_empty() && read_only.is_empty() {
        return Ok(());
    }
    if !missing.is_empty() {
        return Err(CliError::Other(format!(
            "{what} posts in channel {channel}, where {} cannot post. Add the missing members (`buzz paseo workspace create` adds the gateway), then retry. Nothing was posted.",
            missing.join(" and ")
        )));
    }
    Err(CliError::Other(format!(
        "{what} is read-only in this channel ({channel}) for {}: a guest cannot post. Nothing was posted.",
        read_only.join(" and ")
    )))
}

/// Who among the owner, the bridge signer, and the driven agent cannot post
/// in `channel`, from one relay-signed roster: `(missing, read_only)`. A
/// guest is a verified member who may read but not post, so it is listed in
/// `read_only`; any other failure (no entry, bad roster) is `missing`.
fn posting_gaps(
    roster: Option<&Event>,
    relay_key: PublicKey,
    scope: &Scope,
    channel: Uuid,
) -> (Vec<&'static str>, Vec<&'static str>) {
    let role = |key: PublicKey| {
        roster.and_then(|roster| buzz_sdk::gateway::channel_role(roster, relay_key, channel, key))
    };
    let (mut missing, mut read_only) = (Vec::new(), Vec::new());
    let mut check = |key: PublicKey, who: &'static str| match role(key) {
        Some(role) if role.can_post() => {}
        Some(_) => read_only.push(who),
        None => missing.push(who),
    };
    check(scope.owner, "you (the owner)");
    if scope.signer.public_key() != scope.owner {
        check(scope.signer.public_key(), "the Paseo gateway");
    }
    if let Some(agent) = scope.agent {
        check(agent, "the agent");
    }
    (missing, read_only)
}

/// The workspace slug recorded on a thread root, when it carries exactly
/// one non-empty [`WORKSPACE_TAG`] and one of the `trusted` keys (the owner
/// and the bridge's signer) authored it. Other channel members cannot
/// choose a directory.
pub(crate) fn slug_of_root(root: &Event, trusted: &[PublicKey]) -> Option<String> {
    if !trusted.contains(&root.pubkey) {
        return None;
    }
    let mut values = root.tags.iter().filter_map(|tag| {
        let parts = tag.as_slice();
        (parts.first().map(String::as_str) == Some(WORKSPACE_TAG)).then(|| parts.get(1))
    });
    let value = values.next()??;
    let valid = !value.is_empty() && value.len() <= buzz_sdk::PROJECT_D_MAX_LEN;
    (values.next().is_none() && valid).then(|| value.clone())
}

/// Placement step 3: the directory of the live workspace that binds the
/// root's channel, in the shared-channel order (newest `created_at`, then
/// lowest `d`), when that directory exists.
pub(crate) fn bound_directory(home: &Path, root: &Event, live: &Selection) -> Option<PathBuf> {
    let channel = root.tags.iter().find_map(|tag| match tag.as_slice() {
        [name, value, ..] if name == "h" => Uuid::parse_str(value).ok(),
        _ => None,
    })?;
    let owned = live
        .workspaces
        .iter()
        .filter(|workspace| workspace.channel == channel)
        .min_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.slug.cmp(&b.slug))
        });
    // Owned bindings win; a shared channel places in its `@<uuid>` folder.
    let directory = match owned {
        Some(workspace) => workspace.directory.clone(),
        None => live
            .shared
            .iter()
            .find(|shared| shared.channel == channel)?
            .directory(),
    };
    Some(path_of(home, &directory)).filter(|dir| dir.is_dir())
}

/// Placement step 1: the directory of a root's recorded workspace, live or
/// retained, when it exists.
pub(crate) fn recorded_directory(home: &Path, slug: &str) -> Option<PathBuf> {
    Some(path_of(home, &shared::directory_name(slug))).filter(|dir| dir.is_dir())
}

/// The live workspaces of one listing, read at most once, from a lookup at
/// most [`REUSE`] old.
pub(crate) struct Live<'a, R> {
    relay: &'a R,
    owner: PublicKey,
    cache: &'a Cache,
    selection: Option<Arc<Selection>>,
}

impl<'a, R: BridgeRelay> Live<'a, R> {
    pub(crate) fn new(relay: &'a R, owner: PublicKey, cache: &'a Cache) -> Self {
        Self {
            relay,
            owner,
            cache,
            selection: None,
        }
    }

    pub(crate) async fn get(&mut self) -> Result<Arc<Selection>, CliError> {
        if let Some(selection) = &self.selection {
            return Ok(Arc::clone(selection));
        }
        let selection = self.cache.recent(self.relay, self.owner).await?;
        self.selection = Some(Arc::clone(&selection));
        Ok(selection)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lookup {
    Owned,
    All,
}

/// Workspace lookups shared by session creation, `/fresh`, and listing.
/// Session creation and `/fresh` always read the relay; listing reuses a
/// result for [`REUSE`]. A lookup that started before the stored one never
/// replaces it.
pub(crate) struct Cache {
    started: AtomicU64,
    stored: watch::Sender<Option<Arc<Stored>>>,
    /// The bridge's own gateway key, whose delegated creates for the owner
    /// are workspaces too; empty when the bridge signs as the owner.
    gateways: Vec<PublicKey>,
}

impl Default for Cache {
    fn default() -> Self {
        let (stored, _rx) = watch::channel(None);
        Self {
            started: AtomicU64::new(0),
            stored,
            gateways: Vec::new(),
        }
    }
}

struct Stored {
    ticket: u64,
    at: Instant,
    selection: Arc<Selection>,
}

impl Cache {
    /// A cache for `scope`'s owner that also trusts its signer as a gateway.
    pub(crate) fn trusting(scope: &Scope) -> Self {
        let signer = scope.signer.public_key();
        Self {
            gateways: (signer != scope.owner)
                .then_some(signer)
                .into_iter()
                .collect(),
            ..Self::default()
        }
    }

    fn store_if_newer(&self, ticket: u64, at: Instant, selection: &Arc<Selection>) {
        self.stored.send_if_modified(|slot| {
            if slot.as_ref().is_none_or(|stored| stored.ticket < ticket) {
                *slot = Some(Arc::new(Stored {
                    ticket,
                    at,
                    selection: Arc::clone(selection),
                }));
                true
            } else {
                false
            }
        });
    }

    async fn fresh<R: BridgeRelay>(
        &self,
        relay: &R,
        owner: PublicKey,
        lookup: Lookup,
    ) -> Result<Arc<Selection>, CliError> {
        let ticket = self.started.fetch_add(1, Ordering::AcqRel) + 1;
        let at = Instant::now();
        let selection = Arc::new(read(relay, owner, &self.gateways, lookup).await?);
        for skipped in &selection.skipped {
            eprintln!(
                "acp-bridge: skipped Paseo workspace {}: {}",
                skipped.slug, skipped.reason
            );
        }
        // A partial selection would hide shared channels in session/list.
        if lookup == Lookup::All {
            self.store_if_newer(ticket, at, &selection);
        }
        Ok(selection)
    }

    /// A lookup at most [`REUSE`] old, or a fresh one.
    pub(crate) async fn recent<R: BridgeRelay>(
        &self,
        relay: &R,
        owner: PublicKey,
    ) -> Result<Arc<Selection>, CliError> {
        let reused = {
            let stored = self.stored.borrow();
            stored
                .as_ref()
                .filter(|stored| stored.at.elapsed() <= REUSE)
                .map(|stored| Arc::clone(&stored.selection))
        };
        match reused {
            Some(selection) => Ok(selection),
            None => self.fresh(relay, owner, Lookup::All).await,
        }
    }
}

/// One workspace lookup, the reads of `workspaces::load` through the
/// bridge's relay: the owner's projects, then the metadata of the channels
/// they name, both from the writer.
async fn read<R: BridgeRelay>(
    relay: &R,
    owner: PublicKey,
    gateways: &[PublicKey],
    scope: Lookup,
) -> Result<Selection, CliError> {
    let lookup = async {
        // The owner's historical gateway heads count too, so a record from a
        // since-revoked gateway keeps binding; the bridge's own key is trusted.
        let heads = read_all(
            relay,
            json!({"kinds": [buzz_sdk::kind::KIND_AGENT_GATEWAY_DELEGATION], "authors": [owner.to_hex()]}),
        )
        .await?;
        let mut gateways = gateways.to_vec();
        for gateway in shared::granted_gateways(owner, &heads) {
            if !gateways.contains(&gateway) {
                gateways.push(gateway);
            }
        }
        let gateways = gateways.as_slice();
        let authors: Vec<String> = std::iter::once(owner)
            .chain(gateways.iter().copied())
            .map(|key| key.to_hex())
            .collect();
        let projects = read_all(
            relay,
            json!({"kinds": [buzz_core::kind::KIND_PROJECT], "authors": authors}),
        )
        .await?;
        let channels: std::collections::BTreeSet<String> =
            projects.iter().filter_map(channel_tag).collect();
        let channels: Vec<String> = channels.into_iter().collect();
        let mut metadata = Vec::new();
        for chunk in channels.chunks(METADATA_CHUNK) {
            let filter =
                json!({"kinds": [buzz_core::kind::KIND_NIP29_GROUP_METADATA], "#d": chunk});
            metadata.extend(read_all(relay, filter).await?);
        }
        let mut selection =
            shared::select_with_gateways_events(owner, gateways, &projects, &metadata);
        if scope == Lookup::Owned {
            return Ok(selection);
        }
        let owned = selection.workspaces.iter().map(|w| w.channel).collect();
        let relay_key = relay.relay_identity().await?;
        // Shared channels fail closed on their own: a teammate who publishes
        // past the read bound, or any failed shared read, leaves no shared
        // channel routable, but never takes the owner's own workspaces down.
        selection.shared =
            match shared_workspaces::load_shared_with(owner, relay_key, &owned, |filter| {
                read_all(relay, filter)
            })
            .await
            {
                Ok(shared) => shared.shared,
                Err(error) => {
                    eprintln!("shared workspaces unavailable, owned only: {error}");
                    Vec::new()
                }
            };
        Ok(selection)
    };
    tokio::time::timeout(LOOKUP_DEADLINE, lookup)
        .await
        .unwrap_or_else(|_| {
            Err(CliError::Other(format!(
                "Paseo workspace lookup did not finish within {}s; retry",
                LOOKUP_DEADLINE.as_secs()
            )))
        })
        .map_err(|error| CliError::Other(format!("Paseo workspace lookup failed: {error}")))
}

/// The channel a project names, as `workspaces::load` reads it.
fn channel_tag(event: &Event) -> Option<String> {
    let value = event.tags.iter().find_map(|tag| match tag.as_slice() {
        [name, value, ..] if name == "buzz-channel" => Some(value),
        _ => None,
    })?;
    Uuid::parse_str(value)
        .ok()
        .map(|channel| channel.to_string())
}

/// Every event of `filter`, in pages, failing above
/// [`shared::READ_BOUND`] rather than treating a truncated read as complete.
async fn read_all<R: BridgeRelay>(relay: &R, mut filter: Value) -> Result<Vec<Event>, CliError> {
    filter["limit"] = json!(PAGE);
    filter["consistency"] = json!("strong");
    let mut events: Vec<Event> = Vec::new();
    loop {
        let page = relay.query(filter.clone()).await?;
        if page.len() > PAGE {
            return Err(CliError::Other("relay exceeded the page bound".into()));
        }
        let full = page.len() == PAGE;
        let last = page
            .iter()
            .min_by(|a, b| {
                a.created_at
                    .cmp(&b.created_at)
                    .then_with(|| b.id.cmp(&a.id))
            })
            .map(|event| (event.created_at.as_secs(), event.id.to_hex()));
        events.extend(page);
        if events.len() > shared::READ_BOUND as usize {
            return Err(CliError::Other(format!(
                "more than {} events; the read would be incomplete",
                shared::READ_BOUND
            )));
        }
        let Some((until, before_id)) = last.filter(|_| full) else {
            events.sort_by_key(|event| event.id);
            events.dedup_by_key(|event| event.id);
            return Ok(events);
        };
        if filter["until"] == json!(until) && filter["before_id"] == json!(before_id) {
            return Err(CliError::Other(
                "relay did not advance the read cursor".into(),
            ));
        }
        filter["until"] = json!(until);
        filter["before_id"] = json!(before_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A roster signed by `relay` naming each `(key, role)`.
    fn roster_of(relay: &nostr::Keys, channel: Uuid, entries: &[(PublicKey, &str)]) -> Event {
        let mut tags = vec![nostr::Tag::parse(["d", &channel.to_string()]).unwrap()];
        for (key, role) in entries {
            tags.push(nostr::Tag::parse(["p", &key.to_hex(), "", role]).unwrap());
        }
        nostr::EventBuilder::new(nostr::Kind::Custom(39002), "")
            .tags(tags)
            .allow_self_tagging()
            .sign_with_keys(relay)
            .unwrap()
    }

    fn scope_of(owner: PublicKey, signer: nostr::Keys) -> Scope {
        Scope {
            signer,
            owner,
            agent: None,
            channel: None,
            home: PathBuf::from("/nonexistent"),
            paseo_code: PathBuf::from("/nonexistent/paseo-code"),
        }
    }

    #[test]
    fn guests_read_but_neither_the_person_nor_the_gateway_may_post() {
        let (relay, gateway) = (nostr::Keys::generate(), nostr::Keys::generate());
        let owner = nostr::Keys::generate().public_key();
        let channel = Uuid::new_v4();
        let scope = scope_of(owner, gateway.clone());
        let gaps = |entries: &[(PublicKey, &str)]| {
            let roster = roster_of(&relay, channel, entries);
            posting_gaps(Some(&roster), relay.public_key(), &scope, channel)
        };
        let reads = |entries: &[(PublicKey, &str)], key: PublicKey| {
            let roster = roster_of(&relay, channel, entries);
            buzz_sdk::gateway::channel_reader(&roster, relay.public_key(), channel, key)
        };
        let gw = gateway.public_key();
        // Posting roles pass.
        assert_eq!(gaps(&[(owner, "member"), (gw, "member")]), (vec![], vec![]));
        // A guest person is read-only, yet still a reader.
        assert_eq!(
            gaps(&[(owner, "guest"), (gw, "member")]),
            (vec![], vec!["you (the owner)"])
        );
        assert!(reads(&[(owner, "guest")], owner));
        // A non-posting gateway is refused the same way.
        assert_eq!(
            gaps(&[(owner, "member"), (gw, "guest")]),
            (vec![], vec!["the Paseo gateway"])
        );
        // No roster entry stays "missing", not "read-only"; a reader needs one.
        assert_eq!(
            gaps(&[(owner, "member")]),
            (vec!["the Paseo gateway"], vec![])
        );
        assert!(!reads(&[(owner, "member")], gw));
        assert_eq!(
            posting_gaps(None, relay.public_key(), &scope, channel),
            (vec!["you (the owner)", "the Paseo gateway"], vec![])
        );
    }

    #[test]
    fn working_directories_map_to_workspace_directories() {
        let home = Path::new("/home/paseo");
        for (cwd, want) in [
            ("/home/paseo/workspaces/payments", Some("payments")),
            ("/home/paseo/workspaces/payments/", Some("payments")),
            // A subdirectory the user made stays in the workspace.
            (
                "/home/paseo/workspaces/payments/notes/src",
                Some("payments"),
            ),
            ("/home/paseo/workspaces/a/../payments", Some("payments")),
            ("/home/paseo/workspaces/./payments", Some("payments")),
            (
                "/home/paseo/workspaces/payments/notes/../../../code/a/b",
                None,
            ),
            ("/home/paseo/workspaces/payments/..", None),
            ("/home/paseo/workspaces", None),
            (
                "/home/paseo/workspaces/_0123456789abcdef",
                Some("_0123456789abcdef"),
            ),
            ("/home/paseo/code/voltagecloud/ghost-kitchen", None),
            ("/home/paseo/buzz", None),
            ("/home/other/workspaces/payments", None),
            ("workspaces/payments", None),
        ] {
            assert_eq!(directory_of_cwd(home, cwd).as_deref(), want, "{cwd}");
        }
    }

    #[tokio::test]
    async fn cache_rejects_stale_tickets_and_reuses_fresh_entry() {
        let cache = Cache::default();
        let now = Instant::now();
        let first = Arc::new(Selection {
            skipped: vec![crate::commands::paseo::workspaces::Skipped {
                slug: "first".into(),
                reason: "r".into(),
            }],
            ..Selection::default()
        });
        let second = Arc::new(Selection {
            skipped: vec![crate::commands::paseo::workspaces::Skipped {
                slug: "second".into(),
                reason: "r".into(),
            }],
            ..Selection::default()
        });

        // Ticket 2 lands first; an older ticket 1 completing later must not overwrite it.
        cache.store_if_newer(2, now, &second);
        cache.store_if_newer(1, now, &first);
        let stored = cache.stored.borrow();
        let stored = stored.as_ref().expect("stored entry");
        assert_eq!(stored.ticket, 2);
        assert_eq!(stored.selection.skipped[0].slug, "second");
    }

    #[test]
    fn event_metadata_matches_value_metadata_policy() {
        let owner = nostr::Keys::generate();
        let relay = nostr::Keys::generate();
        let channel = Uuid::new_v4();
        let project = nostr::EventBuilder::new(
            nostr::Kind::Custom(buzz_core::kind::KIND_PROJECT as u16),
            "",
        )
        .tags([
            nostr::Tag::parse(["d", "ws-a"]).unwrap(),
            nostr::Tag::parse(["buzz-paseo", "workspace"]).unwrap(),
            nostr::Tag::parse(["buzz-channel", &channel.to_string()]).unwrap(),
        ])
        .sign_with_keys(&owner)
        .unwrap();
        let meta_event = nostr::EventBuilder::new(
            nostr::Kind::Custom(buzz_core::kind::KIND_NIP29_GROUP_METADATA as u16),
            "",
        )
        .tags([
            nostr::Tag::parse(["d", &channel.to_string()]).unwrap(),
            nostr::Tag::parse(["t", "stream"]).unwrap(),
            nostr::Tag::parse(["name", "alpha"]).unwrap(),
            nostr::Tag::parse(["archived", "false"]).unwrap(),
        ])
        .sign_with_keys(&relay)
        .unwrap();
        let meta_value = serde_json::to_value(&meta_event).unwrap();

        let from_value = shared::select_with_gateways(
            owner.public_key(),
            &[],
            std::slice::from_ref(&project),
            std::slice::from_ref(&meta_value),
        );
        let from_event = shared::select_with_gateways_events(
            owner.public_key(),
            &[],
            std::slice::from_ref(&project),
            std::slice::from_ref(&meta_event),
        );
        assert_eq!(from_event.workspaces.len(), 1);
        assert_eq!(from_event.workspaces, from_value.workspaces);
        assert_eq!(from_event.skipped, from_value.skipped);
        assert_eq!(
            from_event.on_archived_channels,
            from_value.on_archived_channels
        );

        let archived_event = nostr::EventBuilder::new(
            nostr::Kind::Custom(buzz_core::kind::KIND_NIP29_GROUP_METADATA as u16),
            "",
        )
        .tags([
            nostr::Tag::parse(["d", &channel.to_string()]).unwrap(),
            nostr::Tag::parse(["t", "stream"]).unwrap(),
            nostr::Tag::parse(["name", "alpha"]).unwrap(),
            nostr::Tag::parse(["archived", "true"]).unwrap(),
        ])
        .sign_with_keys(&relay)
        .unwrap();
        let archived_value = serde_json::to_value(&archived_event).unwrap();
        let arch_from_value = shared::select_with_gateways(
            owner.public_key(),
            &[],
            std::slice::from_ref(&project),
            std::slice::from_ref(&archived_value),
        );
        let arch_from_event = shared::select_with_gateways_events(
            owner.public_key(),
            &[],
            std::slice::from_ref(&project),
            std::slice::from_ref(&archived_event),
        );
        assert_eq!(arch_from_event.on_archived_channels.len(), 1);
        assert_eq!(
            arch_from_event.on_archived_channels,
            arch_from_value.on_archived_channels
        );
        assert_eq!(
            arch_from_event.on_archived_channels[0].channel_name,
            "alpha"
        );
    }
}
