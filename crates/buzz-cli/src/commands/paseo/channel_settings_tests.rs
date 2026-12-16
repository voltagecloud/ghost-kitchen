use super::*;

const ID: &str = "22222222-2222-4222-8222-222222222222";

fn found(name: &str, description: Option<&str>, archived: bool, role: Option<MemberRole>) -> Found {
    Found {
        channel: Channel {
            id: Uuid::parse_str(ID).unwrap(),
            name: name.into(),
            channel_type: "stream".into(),
            private: false,
            archived,
        },
        description: description.map(str::to_owned),
        listed: true,
        role,
    }
}

fn owner(name: &str, description: Option<&str>, archived: bool) -> Found {
    found(name, description, archived, Some(MemberRole::Owner))
}

fn request(text: &str) -> Request {
    Request::parse(text).unwrap()
}

fn marker(error: CliError) -> String {
    match error {
        CliError::Usage(m) | CliError::Auth(m) | CliError::Conflict(m) | CliError::Other(m) => m,
        other => panic!("unexpected error {other:?}"),
    }
}

#[test]
fn requests_use_the_relay_name_and_description_rules() {
    assert_eq!(
        request(r##"{"name":"  #Payments Review ","description":"  Work  "}"##),
        Request {
            name: Some("Payments Review".into()),
            description: Some("Work".into()),
            archived: None,
        }
    );
    assert_eq!(
        request(r#"{"description":"   "}"#).description,
        Some(String::new())
    );
    assert_eq!(request(r#"{"archived":true}"#).archived, Some(true));
    for bad in [
        "{\"name\":\"###\"}",
        r#"{"name":""}"#,
        r#"{"visibility":"private"}"#,
        r#"{"name":1}"#,
        "not json",
    ] {
        let error = Request::parse(bad).unwrap_err();
        assert!(matches!(error, CliError::Usage(_)), "{bad}");
        assert!(marker(error).starts_with(INVALID), "{bad}");
    }
    let long = format!(
        r#"{{"description":"{}"}}"#,
        "é".repeat(MAX_DESCRIPTION_CHARS + 1)
    );
    assert!(marker(Request::parse(&long).unwrap_err()).starts_with(INVALID));
    let limit = format!(
        r#"{{"description":"{}"}}"#,
        "é".repeat(MAX_DESCRIPTION_CHARS)
    );
    assert!(Request::parse(&limit).is_ok());
}

#[test]
fn a_plan_keeps_only_what_differs() {
    let current = owner("Payments", Some("Work"), false);
    assert_eq!(
        plan(
            &current,
            &request(r#"{"name":"Payments","description":"Work","archived":false}"#)
        )
        .unwrap(),
        Changes::default()
    );
    assert_eq!(
        plan(
            &current,
            &request(r#"{"name":"payments","description":"","archived":true}"#)
        )
        .unwrap(),
        Changes {
            name: Some("payments".into()),
            description: Some(String::new()),
            archived: Some(true),
        }
    );
    // No description and an empty one are the same.
    let bare = owner("Payments", None, false);
    assert_eq!(
        plan(&bare, &request(r#"{"description":""}"#)).unwrap(),
        Changes::default()
    );
}

#[test]
fn only_owners_and_admins_of_stream_or_forum_channels_change_settings() {
    let admin = found("Payments", None, false, Some(MemberRole::Admin));
    assert!(plan(&admin, &request(r#"{"archived":true}"#)).is_ok());
    for role in [
        Some(MemberRole::Member),
        Some(MemberRole::Guest),
        Some(MemberRole::Bot),
        None,
    ] {
        let error = plan(
            &found("Payments", None, false, role),
            &request(r#"{"archived":true}"#),
        )
        .unwrap_err();
        assert!(matches!(error, CliError::Auth(_)));
        assert!(marker(error).starts_with(NOT_ALLOWED), "{role:?}");
    }
    let mut dm = owner("Payments", None, false);
    dm.channel.channel_type = "dm".into();
    assert!(
        marker(plan(&dm, &request(r#"{"archived":true}"#)).unwrap_err()).starts_with(INELIGIBLE)
    );
}

#[test]
fn an_archived_channel_changes_only_with_its_unarchive() {
    let archived = owner("Payments", None, true);
    for text in [
        r#"{"name":"Billing"}"#,
        r#"{"description":"x","archived":true}"#,
    ] {
        let error = plan(&archived, &request(text)).unwrap_err();
        assert!(matches!(error, CliError::Conflict(_)));
        assert!(marker(error).starts_with(ARCHIVED), "{text}");
    }
    assert_eq!(
        plan(
            &archived,
            &request(r#"{"name":"Billing","archived":false}"#)
        )
        .unwrap(),
        Changes {
            name: Some("Billing".into()),
            description: None,
            archived: Some(false),
        }
    );
    // Asking for what already holds changes nothing and is not refused.
    assert_eq!(
        plan(
            &archived,
            &request(r#"{"name":"Payments","archived":true}"#)
        )
        .unwrap(),
        Changes::default()
    );
}

#[test]
fn one_event_carries_every_change_and_a_fresh_nonce() {
    let changes = Changes {
        name: Some("Billing".into()),
        description: Some(String::new()),
        archived: Some(false),
    };
    let keys = nostr::Keys::generate();
    let sign = || {
        event(Uuid::parse_str(ID).unwrap(), &changes)
            .unwrap()
            .sign_with_keys(&keys)
            .unwrap()
    };
    let first = sign();
    let second = sign();
    assert_eq!(first.kind, Kind::Custom(9002));
    let tags: Vec<Vec<String>> = first
        .tags
        .iter()
        .map(|tag| tag.as_slice().to_vec())
        .collect();
    assert_eq!(
        &tags[..4],
        &[
            vec!["h".to_owned(), ID.to_owned()],
            vec!["name".to_owned(), "Billing".to_owned()],
            vec!["about".to_owned(), String::new()],
            vec!["archived".to_owned(), "false".to_owned()],
        ]
    );
    assert_eq!(tags[4][0], "nonce");
    assert_eq!(tags.len(), 5);
    // The same change signed twice within one second is two events.
    assert_eq!(first.created_at, second.created_at);
    assert_ne!(first.id, second.id);

    let archive = Changes {
        archived: Some(true),
        ..Changes::default()
    };
    let only: Vec<String> = event(Uuid::parse_str(ID).unwrap(), &archive)
        .unwrap()
        .sign_with_keys(&keys)
        .unwrap()
        .tags
        .iter()
        .map(|tag| tag.as_slice()[0].clone())
        .collect();
    assert_eq!(only, ["h", "archived", "nonce"]);
}

#[test]
fn relay_replies_map_to_fixed_outcomes() {
    let reply = |accepted: bool, message: &str| {
        Ok(json!({"accepted": accepted, "message": message, "event_id": "00"}).to_string())
    };
    assert_eq!(classify(reply(true, "")).unwrap(), Submitted::Written);
    assert_eq!(
        classify(reply(true, "duplicate:")).unwrap(),
        Submitted::Written
    );
    assert_eq!(
        classify(reply(
            false,
            r#"invalid: an open channel named "archived" already exists"#
        ))
        .unwrap(),
        Submitted::NameTaken
    );
    assert_eq!(
        classify(reply(false, "invalid: actor not authorized for name/about/archived/visibility/ttl/label/join_role/unlisted changes")).unwrap(),
        Submitted::NotAllowed
    );
    for message in [
        "invalid: channel is archived",
        "invalid: channel is not archived",
        "invalid: channel is already archived",
    ] {
        assert_eq!(
            classify(reply(false, message)).unwrap(),
            Submitted::Changed,
            "{message}"
        );
    }
    // Another refusal that mentions archiving is not an archive-state race.
    assert_eq!(
        classify(reply(
            false,
            "invalid: auto_join requires an open, unarchived channel"
        ))
        .unwrap(),
        Submitted::Refused("invalid: auto_join requires an open, unarchived channel".into())
    );
    assert_eq!(
        classify(reply(false, "rate-limited: slow down")).unwrap(),
        Submitted::Transient("rate-limited: slow down".into())
    );
    assert_eq!(
        classify(reply(false, "blocked: banned")).unwrap(),
        Submitted::Refused("blocked: banned".into())
    );
    assert_eq!(
        classify(Err(CliError::Relay {
            status: 403,
            body: "restricted: no".into()
        }))
        .unwrap(),
        Submitted::Refused("restricted: no".into())
    );
    assert!(classify(Err(CliError::Relay {
        status: 503,
        body: String::new()
    }))
    .is_err());
    assert!(classify(Err(CliError::Other("connection reset".into()))).is_err());
}

#[test]
fn a_change_is_confirmed_only_when_the_re_read_holds_all_of_it() {
    let changes = Changes {
        name: Some("Billing".into()),
        description: Some(String::new()),
        archived: Some(true),
    };
    assert!(confirmed(&owner("Billing", None, true), &changes));
    assert!(!confirmed(&owner("billing", None, true), &changes));
    assert!(!confirmed(&owner("Billing", Some("Work"), true), &changes));
    assert!(!confirmed(&owner("Billing", None, false), &changes));
    assert!(confirmed(
        &owner("Anything", Some("x"), false),
        &Changes::default()
    ));
}

#[test]
fn the_summary_names_the_role_and_whether_it_may_edit() {
    let summary = summary(&found(
        "Payments",
        Some("Work"),
        true,
        Some(MemberRole::Admin),
    ));
    assert_eq!(
        summary,
        json!({
            "channel_id": ID, "name": "Payments", "description": "Work", "type": "stream",
            "visibility": "open", "listed": true, "archived": true, "role": "admin", "can_edit": true,
        })
    );
    let member = super::summary(&found("Payments", None, false, None));
    assert_eq!(member["role"], Value::Null);
    assert_eq!(member["can_edit"], false);
}
