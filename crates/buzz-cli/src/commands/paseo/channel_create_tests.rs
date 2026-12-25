use super::*;

fn metadata(id: &str, name: &str, flags: &[&str], channel_type: &str) -> Value {
    let mut tags = vec![json!(["d", id]), json!(["name", name])];
    tags.extend(flags.iter().map(|flag| json!([flag])));
    tags.push(json!(["t", channel_type]));
    json!({"kind": 39000, "tags": tags})
}

const ID: &str = "11111111-1111-4111-8111-111111111111";

#[test]
fn requests_use_the_relay_name_and_description_rules() {
    let request = Request::new("  #Payments Review ", "private", Some("  ")).unwrap();
    assert_eq!(
        request,
        Request {
            name: "Payments Review".into(),
            private: true,
            description: None,
        }
    );
    assert_eq!(request.visibility(), "private");
    assert_eq!(
        Request::new("x", "open", None).unwrap().visibility(),
        "open"
    );
    assert!(matches!(
        Request::new(" # ", "open", None),
        Err(CliError::Usage(_))
    ));
    assert!(Request::new(&"n".repeat(255), "open", None).is_ok());
    assert!(matches!(
        Request::new(&"n".repeat(256), "open", None),
        Err(CliError::Usage(_))
    ));
    assert!(Request::new("x", "open", Some(&"d".repeat(1_000))).is_ok());
    assert!(matches!(
        Request::new("x", "open", Some(&"d".repeat(1_001))),
        Err(CliError::Usage(_))
    ));
}

#[test]
fn only_a_listed_stream_or_forum_takes_a_name_ignoring_case() {
    let listed = metadata(ID, "Payments", &["public"], "stream");
    assert!(listed_name_taken(std::slice::from_ref(&listed), "payments"));
    assert!(listed_name_taken(
        &[metadata(ID, "payments", &["public", "archived"], "forum")],
        "PAYMENTS"
    ));
    assert!(!listed_name_taken(&[listed], "payments-2"));
    // Private and unlisted channels, and other channel types, may repeat names.
    assert!(!listed_name_taken(
        &[metadata(ID, "payments", &["private"], "stream")],
        "payments"
    ));
    assert!(!listed_name_taken(
        &[metadata(ID, "payments", &["public", "unlisted"], "stream")],
        "payments"
    ));
    assert!(!listed_name_taken(
        &[metadata(ID, "payments", &["public"], "dm")],
        "payments"
    ));
}

#[test]
fn relay_replies_classify_into_fixed_outcomes() {
    let reply = |accepted: bool, message: &str| {
        Ok(json!({"accepted": accepted, "message": message}).to_string())
    };
    assert_eq!(classify(reply(true, "")).unwrap(), Submitted::Created);
    // The same event resent, and another create for a taken ID.
    assert_eq!(
        classify(reply(true, "duplicate:")).unwrap(),
        Submitted::IdTaken
    );
    assert_eq!(
        classify(reply(false, "duplicate: channel already exists")).unwrap(),
        Submitted::IdTaken
    );
    assert_eq!(
        classify(reply(
            false,
            "invalid: an open channel named \"payments\" already exists"
        ))
        .unwrap(),
        Submitted::NameTaken
    );
    assert_eq!(
        classify(Err(CliError::Relay {
            status: 400,
            body: "invalid: an open channel named \"x\" already exists".into(),
        }))
        .unwrap(),
        Submitted::NameTaken
    );
    assert_eq!(
        classify(Err(CliError::Relay {
            status: 403,
            body: "restricted: insufficient scope (need channels:write)".into(),
        }))
        .unwrap(),
        Submitted::Refused("restricted: insufficient scope (need channels:write)".into())
    );
    // An unknown outcome propagates, so the caller retries with the same ID.
    assert!(matches!(
        classify(Err(CliError::DeliveryUnknown("timeout".into()))),
        Err(CliError::DeliveryUnknown(_))
    ));
    assert!(matches!(
        classify(Err(CliError::Relay {
            status: 503,
            body: "unavailable".into(),
        })),
        Err(CliError::Relay { status: 503, .. })
    ));
}

#[test]
fn rate_limits_and_relay_errors_are_transient_not_refusals() {
    let reply = |message: &str| Ok(json!({"accepted": false, "message": message}).to_string());
    assert_eq!(
        classify(reply("rate-limited: slow down")).unwrap(),
        Submitted::Transient("rate-limited: slow down".into())
    );
    assert_eq!(
        classify(reply("error: database busy")).unwrap(),
        Submitted::Transient("error: database busy".into())
    );
    assert_eq!(
        classify(reply("blocked: banned")).unwrap(),
        Submitted::Refused("blocked: banned".into())
    );
}

#[test]
fn membership_denial_before_create_and_during_readback_have_different_outcomes() {
    use crate::error::{error_json, exit_code};
    let denied = || CliError::Relay {
        status: 403,
        body: "relay_membership_required".into(),
    };
    let preflight = create_error(preflight_error(denied()));
    let readback = create_error(denied());
    assert_eq!(exit_code(&preflight), 3);
    assert_eq!(exit_code(&readback), 3);
    assert_eq!(preflight.to_string(), readback.to_string());
    assert_eq!(
        error_json(&preflight)["channel_create"],
        json!({"outcome": "refused", "code": "membership_required"})
    );
    assert_eq!(
        error_json(&readback),
        json!({
            "error": "auth_error", "message": "relay error 403: relay_membership_required",
            "retryable": false, "channel_create": {"outcome": "unconfirmed"}
        })
    );
}

#[test]
fn an_invalid_ack_or_lost_reply_never_authorizes_editing_the_channel() {
    use crate::error::error_json;
    for result in [
        Ok(json!({"message":"channel_create_refused"}).to_string()),
        Ok(json!({"accepted":"false","message":"blocked: no"}).to_string()),
        Err(CliError::DeliveryUnknown("channel_name_taken".into())),
        Err(CliError::Relay {
            status: 503,
            body: "relay_membership_required".into(),
        }),
    ] {
        let error = create_error(classify(result).unwrap_err());
        assert_eq!(
            error_json(&error)["channel_create"],
            json!({"outcome": "unconfirmed"})
        );
        assert_eq!(error_json(&error)["retryable"], false);
    }
}

#[test]
fn a_create_refusal_keeps_its_code_despite_misleading_detail() {
    for (message, code) in [
        ("policy: channel_name_taken", "policy"),
        (
            "restricted: relay_membership_required",
            "membership_required",
        ),
        ("blocked: policy: relay_membership_required", "not_allowed"),
    ] {
        let error = create_error(relay_refusal(message));
        assert_eq!(crate::error::exit_code(&error), 4);
        assert_eq!(
            crate::error::error_json(&error)["channel_create"],
            json!({"outcome": "refused", "code": code})
        );
    }
}

#[test]
fn an_existing_channel_must_match_the_request() {
    let request = Request::new("Payments", "private", Some("Work")).unwrap();
    let found = |name: &str, private: bool, description: Option<&str>| Found {
        channel: Channel {
            id: Uuid::parse_str(ID).unwrap(),
            name: name.into(),
            channel_type: "stream".into(),
            private,
            archived: false,
        },
        description: description.map(str::to_owned),
        listed: !private,
        role: Some(MemberRole::Owner),
    };
    assert!(!differs(&found("Payments", true, Some("Work")), &request));
    assert!(differs(&found("Payments", false, Some("Work")), &request));
    assert!(differs(&found("payments", true, Some("Work")), &request));
    assert!(differs(&found("Payments", true, None), &request));
    let bare = Request::new("Payments", "open", None).unwrap();
    assert!(!differs(&found("Payments", false, None), &bare));
}
