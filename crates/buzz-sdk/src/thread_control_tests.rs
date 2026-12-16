use super::*;
use nostr::{EventBuilder, Keys, Tag, Timestamp};

fn event(tags: Vec<Vec<String>>, time: u64) -> Event {
    EventBuilder::new(Kind::Custom(9), "Paused all agents in this thread.")
        .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
        .custom_created_at(Timestamp::from(time))
        .sign_with_keys(&Keys::generate())
        .unwrap()
}

fn control_tags(channel: Uuid, root: EventId, marker: &str, action: &str) -> Vec<Vec<String>> {
    vec![
        vec!["h".into(), channel.to_string()],
        vec!["e".into(), root.to_hex(), "".into(), marker.into()],
        vec![THREAD_CONTROL_TAG.into(), VERSION.into(), action.into()],
    ]
}

#[test]
fn parses_stop_and_resume_as_direct_replies() {
    let (channel, root) = (Uuid::new_v4(), EventId::all_zeros());
    for (marker, action, want) in [
        ("reply", "stop", Action::Stop),
        ("root", "resume", Action::Resume),
    ] {
        let e = event(control_tags(channel, root, marker, action), 10);
        let c = parse(&e).unwrap();
        assert_eq!(
            (c.channel, c.root, c.action, c.author),
            (channel, root, want, e.pubkey)
        );
    }
}

#[test]
fn malformed_controls_are_ignored() {
    let (channel, root) = (Uuid::new_v4(), EventId::all_zeros());
    let mut nested = control_tags(channel, root, "root", "stop");
    nested.push(vec!["e".into(), root.to_hex(), "".into(), "reply".into()]);
    let mut doubled = control_tags(channel, root, "reply", "stop");
    doubled.push(vec![
        THREAD_CONTROL_TAG.into(),
        VERSION.into(),
        "resume".into(),
    ]);
    let cases = [
        control_tags(channel, root, "reply", "pause"),
        control_tags(channel, root, "mention", "stop"),
        vec![
            vec!["h".into(), channel.to_string()],
            vec!["e".into(), root.to_hex(), "".into(), "reply".into()],
            vec![THREAD_CONTROL_TAG.into(), "2".into(), "stop".into()],
        ],
        vec![
            vec!["e".into(), root.to_hex(), "".into(), "reply".into()],
            vec![THREAD_CONTROL_TAG.into(), VERSION.into(), "stop".into()],
        ],
        nested,
        doubled,
    ];
    for tags in cases {
        assert_eq!(parse(&event(tags.clone(), 10)), None, "{tags:?}");
    }
}

/// Design guards "Stop wins a tie", "Stop is always honored" and "one resume
/// per member per minute", on the vectors `progress.mjs` also runs.
#[test]
fn shared_vectors_decide_the_pause() {
    let doc: serde_json::Value =
        serde_json::from_str(include_str!("thread_control_vectors.json")).unwrap();
    let cases = doc["cases"].as_array().unwrap();
    assert!(cases.len() >= 15);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let controls: Vec<(Control, String)> = case["controls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                let id = EventId::from_hex(&format!("{:064x}", c["id"].as_u64().unwrap())).unwrap();
                let action = match c["action"].as_str().unwrap() {
                    "stop" => Action::Stop,
                    _ => Action::Resume,
                };
                let control = Control {
                    id,
                    author: Keys::generate().public_key(),
                    channel: Uuid::nil(),
                    root: EventId::all_zeros(),
                    action,
                    created_at: c["at"].as_u64().unwrap(),
                };
                (control, c["who"].as_str().unwrap().to_string())
            })
            .collect();
        let complete_from = case["complete_from"].as_u64().unwrap();
        let want = case["paused_by"].as_u64();
        let got = paused_by(&controls, complete_from)
            .map(|(c, _)| u64::from_str_radix(&c.id.to_hex()[48..], 16).unwrap());
        assert_eq!(got, want, "{name}");
        // The order controls arrive in does not matter.
        let mut reversed = controls.clone();
        reversed.reverse();
        let got = paused_by(&reversed, complete_from)
            .map(|(c, _)| u64::from_str_radix(&c.id.to_hex()[48..], 16).unwrap());
        assert_eq!(got, want, "{name}, reversed");
    }
}
