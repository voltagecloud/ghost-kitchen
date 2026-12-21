//! Parse a channel's authoritative NIP-MP project home for ACP `[Context]`.

use std::collections::HashMap;

use serde::Deserialize;

/// Typed Nostr event projection for NIP-MP project-home resolution.
///
/// Deserializes both full [`nostr::Event`] JSON and signature-omitted bridge
/// `/query` payloads at the boundary, eliminating raw `serde_json::Value`
/// probing inside project-home authority resolution.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ProjectHomeEvent {
    pub kind: u16,
    pub pubkey: String,
    #[serde(default)]
    pub tags: Vec<Vec<String>>,
}

impl From<&nostr::Event> for ProjectHomeEvent {
    fn from(event: &nostr::Event) -> Self {
        Self {
            kind: event.kind.as_u16(),
            pubkey: event.pubkey.to_hex(),
            tags: event
                .tags
                .iter()
                .map(|tag| tag.as_slice().to_vec())
                .collect(),
        }
    }
}

/// Project identity attached to a home channel in agent prompts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptProjectInfo {
    pub name: String,
    pub slug: String,
    pub owner: String,
    pub coordinate: String,
    pub default_repo_owner: Option<String>,
    pub default_repo_id: Option<String>,
}

/// Resolve one listed project whose member repository authoritatively binds the channel.
///
/// A project's own `buzz-channel` is presentation metadata and cannot establish
/// authority. A candidate is accepted only when one of its `a` members resolves
/// to a live `kind:30617` whose first `buzz-channel` is `channel_id` and whose
/// owner (or `maintainers`) authorizes the project signer. Ambiguity fails closed.
pub fn pick_authoritative_project_home(
    project_events: &[ProjectHomeEvent],
    repo_events: &[ProjectHomeEvent],
    channel_id: &str,
) -> Option<PromptProjectInfo> {
    let repos = authoritative_channel_repos(repo_events, channel_id);
    let mut matches = project_events.iter().filter_map(|event| {
        if event_is_unlisted(event) || !event_has_tag_value(event, "buzz-channel", channel_id) {
            return None;
        }
        let mut project = parse_prompt_project(event)?;
        let signer = project.owner.as_str();
        let authoritative_member =
            tag_values(event, "a")
                .filter_map(parse_repo_coord)
                .find(|(owner, id)| {
                    repos
                        .get(&(owner.clone(), id.clone()))
                        .is_some_and(|maintainers| {
                            owner.eq_ignore_ascii_case(signer)
                                || maintainers.iter().any(|m| m.eq_ignore_ascii_case(signer))
                        })
                })?;
        project.default_repo_owner = Some(authoritative_member.0);
        project.default_repo_id = Some(authoritative_member.1);
        Some(project)
    });
    let home = matches.next()?;
    matches.next().is_none().then_some(home)
}

fn authoritative_channel_repos(
    events: &[ProjectHomeEvent],
    channel_id: &str,
) -> HashMap<(String, String), Vec<String>> {
    events
        .iter()
        .filter_map(|event| {
            if event.kind != 30617
                || event_is_unlisted(event)
                || first_tag_value(event, "buzz-channel") != Some(channel_id)
            {
                return None;
            }
            let owner = event.pubkey.trim().to_ascii_lowercase();
            if owner.len() != 64 {
                return None;
            }
            let id = first_tag_value(event, "d")?.trim();
            if id.is_empty() {
                return None;
            }
            let maintainers = multi_tag_values(event, "maintainers")
                .map(str::to_ascii_lowercase)
                .collect();
            Some(((owner, id.to_string()), maintainers))
        })
        .collect()
}

fn first_tag_value<'a>(event: &'a ProjectHomeEvent, name: &'static str) -> Option<&'a str> {
    tag_values(event, name).next()
}

fn tag_values<'a>(
    event: &'a ProjectHomeEvent,
    name: &'static str,
) -> impl Iterator<Item = &'a str> {
    event
        .tags
        .iter()
        .filter(move |tag| tag.first().map(String::as_str) == Some(name))
        .filter_map(|tag| tag.get(1).map(String::as_str))
}

fn multi_tag_values<'a>(
    event: &'a ProjectHomeEvent,
    name: &'static str,
) -> impl Iterator<Item = &'a str> {
    event
        .tags
        .iter()
        .filter(move |tag| tag.first().map(String::as_str) == Some(name))
        .flat_map(|tag| tag.iter().skip(1).map(String::as_str))
}

fn event_has_tag_value(event: &ProjectHomeEvent, name: &'static str, value: &str) -> bool {
    tag_values(event, name).any(|candidate| candidate == value)
}

fn event_is_unlisted(event: &ProjectHomeEvent) -> bool {
    event_has_tag_value(event, "buzz-visibility", "unlisted")
}

fn parse_prompt_project(event: &ProjectHomeEvent) -> Option<PromptProjectInfo> {
    if event.kind != 30621 {
        return None;
    }
    let owner = event.pubkey.trim().to_ascii_lowercase();
    if owner.len() != 64 {
        return None;
    }
    let slug = first_tag_value(event, "d")?.trim().to_string();
    if slug.is_empty() {
        return None;
    }
    let name = first_tag_value(event, "name")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(&slug)
        .to_string();
    Some(PromptProjectInfo {
        name,
        coordinate: format!("30621:{owner}:{slug}"),
        slug,
        owner,
        default_repo_owner: None,
        default_repo_id: None,
    })
}

fn parse_repo_coord(value: &str) -> Option<(String, String)> {
    let mut parts = value.splitn(3, ':');
    let kind = parts.next()?;
    let owner = parts.next()?.trim().to_ascii_lowercase();
    let id = parts.next()?.trim();
    if kind != "30617" || owner.len() != 64 || id.is_empty() {
        return None;
    }
    Some((owner, id.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNEL_ID: &str = "11111111-1111-4111-8111-111111111111";

    fn project(owner: &str, slug: &str, repo: &str) -> ProjectHomeEvent {
        ProjectHomeEvent {
            pubkey: owner.into(),
            kind: 30621,
            tags: vec![
                vec!["d".into(), slug.into()],
                vec!["name".into(), slug.into()],
                vec!["buzz-channel".into(), CHANNEL_ID.into()],
                vec!["a".into(), repo.into()],
            ],
        }
    }

    fn repo(owner: &str, id: &str, channel: &str, extra: Vec<Vec<String>>) -> ProjectHomeEvent {
        let mut tags = vec![
            vec!["d".into(), id.into()],
            vec!["buzz-channel".into(), channel.into()],
        ];
        tags.extend(extra);
        ProjectHomeEvent {
            pubkey: owner.into(),
            kind: 30617,
            tags,
        }
    }

    #[test]
    fn requires_repo_owned_channel_binding() {
        let owner = "a".repeat(64);
        let coord = format!("30617:{owner}:game");
        let home = pick_authoritative_project_home(
            &[project(&owner, "game", &coord)],
            &[repo(&owner, "game", CHANNEL_ID, vec![])],
            CHANNEL_ID,
        )
        .unwrap();
        assert_eq!(home.default_repo_id.as_deref(), Some("game"));

        assert!(pick_authoritative_project_home(
            &[project(&owner, "game", &coord)],
            &[],
            CHANNEL_ID
        )
        .is_none());
    }

    #[test]
    fn hostile_project_cannot_claim_foreign_repo() {
        let owner = "a".repeat(64);
        let attacker = "b".repeat(64);
        let coord = format!("30617:{owner}:game");
        assert!(pick_authoritative_project_home(
            &[project(&attacker, "spoof", &coord)],
            &[repo(&owner, "game", CHANNEL_ID, vec![])],
            CHANNEL_ID,
        )
        .is_none());
    }

    #[test]
    fn repo_maintainer_can_authorize_project() {
        let owner = "a".repeat(64);
        let maintainer = "b".repeat(64);
        let coord = format!("30617:{owner}:game");
        let home = pick_authoritative_project_home(
            &[project(&maintainer, "suite", &coord)],
            &[repo(
                &owner,
                "game",
                CHANNEL_ID,
                vec![vec![
                    "maintainers".into(),
                    "c".repeat(64),
                    maintainer.clone(),
                ]],
            )],
            CHANNEL_ID,
        )
        .unwrap();
        assert_eq!(home.owner, maintainer);
    }

    #[test]
    fn ambiguous_authoritative_projects_fail_closed() {
        let owner = "a".repeat(64);
        let coord = format!("30617:{owner}:game");
        assert!(pick_authoritative_project_home(
            &[
                project(&owner, "one", &coord),
                project(&owner, "two", &coord)
            ],
            &[repo(&owner, "game", CHANNEL_ID, vec![])],
            CHANNEL_ID,
        )
        .is_none());
    }

    #[test]
    fn first_repo_channel_binding_is_authoritative() {
        let owner = "a".repeat(64);
        let coord = format!("30617:{owner}:game");
        let other = "22222222-2222-4222-8222-222222222222";
        let mut announcement = repo(&owner, "game", other, vec![]);
        announcement
            .tags
            .push(vec!["buzz-channel".into(), CHANNEL_ID.into()]);
        assert!(pick_authoritative_project_home(
            &[project(&owner, "game", &coord)],
            &[announcement],
            CHANNEL_ID
        )
        .is_none());
    }

    #[test]
    fn accepts_signed_nostr_events_directly() {
        let keys = nostr::Keys::generate();
        let owner = keys.public_key().to_hex();
        let coord = format!("30617:{owner}:game");
        let project_event = nostr::EventBuilder::new(nostr::Kind::Custom(30621), "")
            .tags([
                nostr::Tag::parse(["d", "game"]).unwrap(),
                nostr::Tag::parse(["name", "Game"]).unwrap(),
                nostr::Tag::parse(["buzz-channel", CHANNEL_ID]).unwrap(),
                nostr::Tag::parse(["a", &coord]).unwrap(),
            ])
            .sign_with_keys(&keys)
            .unwrap();
        let repo_event = nostr::EventBuilder::new(nostr::Kind::Custom(30617), "")
            .tags([
                nostr::Tag::parse(["d", "game"]).unwrap(),
                nostr::Tag::parse(["buzz-channel", CHANNEL_ID]).unwrap(),
            ])
            .sign_with_keys(&keys)
            .unwrap();

        let home = pick_authoritative_project_home(
            &[ProjectHomeEvent::from(&project_event)],
            &[ProjectHomeEvent::from(&repo_event)],
            CHANNEL_ID,
        )
        .unwrap();
        assert_eq!(home.name, "Game");
        assert_eq!(home.slug, "game");
        assert_eq!(home.owner, owner);
        assert_eq!(home.default_repo_id.as_deref(), Some("game"));
    }
}
