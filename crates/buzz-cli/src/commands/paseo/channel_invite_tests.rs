//! Invites against the fixture relay of the channel member tests.
use super::super::channel_members::set_with;
use super::super::channel_members::tests::{gateway_profile, grant, key, profile, revoke, Fixture};
use super::*;
use buzz_sdk::gateway::{Permission, Permissions};
use nostr::Keys;

fn now() -> u64 {
    Timestamp::now().as_secs()
}

fn log() -> (tempfile::TempDir, InviteLog) {
    let dir = tempfile::tempdir().unwrap();
    let log = InviteLog::at(dir.path().join("invites.json"));
    (dir, log)
}

impl Fixture {
    /// A person on the community list whose keys the test can sign with.
    fn invitee(&self, name: &str) -> Keys {
        let keys = Keys::generate();
        let mut relay = self.relay.lock().unwrap();
        relay.events.push(profile(&keys, name, None, false));
        relay
            .community
            .get_or_insert_default()
            .push(keys.public_key());
        keys
    }

    /// A gateway the person delegates live and that names the person: bound.
    fn bound_gateway(&self, owner: &Keys, community: bool) -> PublicKey {
        let gateway = Keys::generate();
        let mut relay = self.relay.lock().unwrap();
        relay
            .events
            .push(gateway_profile(&gateway, "hosted", owner.public_key()));
        relay
            .events
            .push(grant(owner, gateway.public_key(), now() - 10, now() + 3600));
        if community {
            relay
                .community
                .get_or_insert_default()
                .push(gateway.public_key());
        }
        gateway.public_key()
    }

    async fn invite(&self, log: &InviteLog, channel: Uuid, invitee: PublicKey) -> Value {
        invite(
            &self.client,
            self.owner.public_key(),
            Acting::Owner,
            log,
            channel,
            invitee,
            Some(Desired::Member),
        )
        .await
        .unwrap()
    }

    async fn set_logged(&self, log: &InviteLog, changes: &[(Uuid, PublicKey, &str)]) -> Value {
        let changes: Vec<Value> = changes
            .iter()
            .map(|(channel, key, role)| json!({"channel_id": channel, "pubkey": key, "role": role}))
            .collect();
        set_with(
            &self.client,
            self.owner.public_key(),
            Acting::Owner,
            &json!({ "changes": changes }).to_string(),
            log,
        )
        .await
        .unwrap()
    }

    /// The keys of membership writes in order, each tagged add or remove.
    fn write_order(&self) -> Vec<(u16, String)> {
        self.relay
            .lock()
            .unwrap()
            .writes
            .iter()
            .map(|event| {
                let target = event
                    .tags
                    .iter()
                    .find_map(|t| match t.as_slice() {
                        [k, v, ..] if k == "p" => Some(v.clone()),
                        _ => None,
                    })
                    .unwrap();
                (event.kind.as_u16(), target)
            })
            .collect()
    }
}

fn statuses(report: &Value) -> Vec<(String, String)> {
    report["gateways"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["pubkey"].as_str().unwrap_or("").to_owned(),
                row["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[tokio::test]
async fn an_invite_adds_the_person_then_their_live_bound_gateway_and_logs_it() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let gateway = f.bound_gateway(&ada, true);
    let (_dir, log) = log();

    let report = f.invite(&log, team, ada.public_key()).await;
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["person"]["status"], "added");
    assert_eq!(statuses(&report), [(gateway.to_hex(), "added".into())]);
    let roles = f.roles(team);
    assert!(roles.contains(&(ada.public_key().to_hex(), "member".into())));
    assert!(
        roles.contains(&(gateway.to_hex(), "member".into())),
        "never admin"
    );
    assert_eq!(
        f.write_order()
            .iter()
            .map(|(_, k)| k.clone())
            .collect::<Vec<_>>(),
        [ada.public_key().to_hex(), gateway.to_hex()],
        "the person first"
    );
    let entry = log.entry(team, ada.public_key()).unwrap().unwrap();
    assert_eq!(entry.gateways, vec![gateway]);

    // A retry sends nothing and still logs the gateway.
    let writes = f.write_count();
    let again = f.invite(&log, team, ada.public_key()).await;
    assert_eq!(again["ok"], true);
    assert_eq!(again["person"]["status"], "already_member");
    assert_eq!(
        statuses(&again),
        [(gateway.to_hex(), "already_member".into())]
    );
    assert_eq!(f.write_count(), writes);
    assert_eq!(
        log.entry(team, ada.public_key()).unwrap().unwrap().gateways,
        vec![gateway]
    );
}

#[tokio::test]
async fn a_key_the_invitee_names_but_that_names_someone_else_is_unbound() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let mallory = Keys::generate();
    // Ada's head names a key whose own profile names Mallory.
    let claimed = Keys::generate();
    {
        let mut relay = f.relay.lock().unwrap();
        relay
            .events
            .push(gateway_profile(&claimed, "theirs", mallory.public_key()));
        relay
            .events
            .push(grant(&ada, claimed.public_key(), now() - 10, now() + 3600));
        relay
            .community
            .get_or_insert_default()
            .push(claimed.public_key());
        // Mallory's own head naming a bound key is not Ada's grant.
        let theirs = Keys::generate();
        relay
            .events
            .push(gateway_profile(&theirs, "t", ada.public_key()));
        relay.events.push(grant(
            &mallory,
            theirs.public_key(),
            now() - 10,
            now() + 3600,
        ));
        relay
            .community
            .get_or_insert_default()
            .push(theirs.public_key());
    }
    let (_dir, log) = log();
    let report = f.invite(&log, team, ada.public_key()).await;
    assert_eq!(
        statuses(&report),
        [(claimed.public_key().to_hex(), "unbound".into())]
    );
    assert_eq!(report["ok"], true, "a skip is not a failure");
    assert!(!f
        .roles(team)
        .iter()
        .any(|(k, _)| *k == claimed.public_key().to_hex()));
    assert!(log.entry(team, ada.public_key()).unwrap().is_none());
}

#[tokio::test]
async fn expired_revoked_and_absent_grants_are_skipped_with_their_reasons() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let (expired, revoked) = (Keys::generate(), Keys::generate());
    {
        let mut relay = f.relay.lock().unwrap();
        for gw in [&expired, &revoked] {
            relay
                .events
                .push(gateway_profile(gw, "g", ada.public_key()));
            relay
                .community
                .get_or_insert_default()
                .push(gw.public_key());
        }
        relay.events.push(grant(
            &ada,
            expired.public_key(),
            now() - 7200,
            now() - 3600,
        ));
        relay
            .events
            .push(grant(&ada, revoked.public_key(), now() - 200, now() + 3600));
        relay
            .events
            .push(revoke(&ada, revoked.public_key(), now() - 100));
    }
    let (_dir, log) = log();
    let report = f.invite(&log, team, ada.public_key()).await;
    let mut got = statuses(&report);
    got.retain(|(key, _)| !key.is_empty());
    got.sort();
    let mut want = vec![
        (expired.public_key().to_hex(), "expired".to_owned()),
        (revoked.public_key().to_hex(), "revoked".to_owned()),
    ];
    want.sort();
    assert_eq!(got, want);
    assert_eq!(report["no_live_grant"], true);

    // No head at all: the person is added and the report says so.
    let bob = f.invitee("Bob");
    let report = f.invite(&log, team, bob.public_key()).await;
    assert_eq!(report["no_live_grant"], true);
    assert_eq!(report["gateways"][0]["status"], "no_live_grant");
    assert_eq!(report["person"]["status"], "added");
}

#[tokio::test]
async fn policy_refuses_a_gateway_outside_the_community_and_a_person_who_refuses() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let outside = f.bound_gateway(&ada, false);
    let (_dir, log) = log();
    let report = f.invite(&log, team, ada.public_key()).await;
    assert_eq!(statuses(&report), [(outside.to_hex(), "policy".into())]);
    assert!(log.entry(team, ada.public_key()).unwrap().is_none());

    // The person's own add policy refuses: nothing else is attempted.
    let bob = f.invitee("Bob");
    f.bound_gateway(&bob, true);
    f.relay.lock().unwrap().refusal = Some("policy: invitee refuses additions".into());
    let before = f.write_count();
    let report = f.invite(&log, team, bob.public_key()).await;
    assert_eq!(report["ok"], false);
    assert_eq!(report["person"]["status"], "person_refuses_additions");
    assert_eq!(report["gateways"].as_array().unwrap().len(), 0);
    assert_eq!(f.write_count(), before + 1);

    // An archived channel refuses everything locally.
    f.relay.lock().unwrap().refusal = None;
    let old = f.channel("old", "stream", true, "owner");
    let report = f.invite(&log, old, bob.public_key()).await;
    assert_eq!(report["person"]["status"], "channel_archived");
}

#[tokio::test]
async fn a_restriction_removes_the_logged_gateways_first_then_the_person() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let gateway = f.bound_gateway(&ada, true);
    // Ada's other bound gateway, already in the channel when she is invited,
    // is logged too, so removing her removes it.
    let other = f.bound_gateway(&ada, true);
    f.list(team, other, "member");
    let (_dir, log) = log();
    f.invite(&log, team, ada.public_key()).await;
    let start = f.write_count();

    let report = f
        .set_logged(&log, &[(team, ada.public_key(), "absent")])
        .await;
    assert_eq!(report["results"][0]["ok"], true, "{report}");
    assert_eq!(report["results"][0]["gateways"][0]["status"], "removed");
    let order: Vec<_> = f.write_order().into_iter().skip(start).collect();
    let (persons, gateways): (Vec<_>, Vec<_>) = order
        .iter()
        .cloned()
        .partition(|(_, key)| *key == ada.public_key().to_hex());
    assert_eq!(persons.len(), 1);
    assert_eq!(order.last().unwrap().1, ada.public_key().to_hex());
    let mut removed: Vec<String> = gateways.into_iter().map(|(_, key)| key).collect();
    removed.sort();
    let mut expected = vec![gateway.to_hex(), other.to_hex()];
    expected.sort();
    assert_eq!(removed, expected, "gateways first, then the person");
    let roles = f.roles(team);
    assert!(
        !roles.iter().any(|(key, _)| *key == other.to_hex()),
        "a bound gateway found at invite time is removed with its person"
    );
    assert!(log.entry(team, ada.public_key()).unwrap().is_none());
}

#[tokio::test]
async fn a_reinvite_clears_a_pending_removal() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let gateway = f.bound_gateway(&ada, true);
    let (_dir, log) = log();
    log.update(team, ada.public_key(), |entry| {
        entry.gateways.push(gateway);
        entry.pending = InvitePendingState::Removing;
    })
    .unwrap();
    let report = f.invite(&log, team, ada.public_key()).await;
    assert_eq!(report["ok"], true, "{report}");
    let entry = log.entry(team, ada.public_key()).unwrap().unwrap();
    assert_ne!(
        entry.pending,
        InvitePendingState::Removing,
        "converge must not remove the re-added gateway"
    );
    assert!(entry.gateways.contains(&gateway));
}

#[tokio::test]
async fn a_grant_of_access_changes_the_person_first_and_a_gateway_is_never_admin() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let gateway = f.bound_gateway(&ada, true);
    let (_dir, log) = log();
    f.invite(&log, team, ada.public_key()).await;
    // Someone promoted the gateway by hand.
    {
        let mut relay = f.relay.lock().unwrap();
        let roster = &mut relay
            .rosters
            .iter_mut()
            .find(|(id, _)| *id == team)
            .unwrap()
            .1;
        roster.retain(|t| t[1] != gateway.to_hex());
        roster.push(super::super::channel_members::tests::p(&gateway, "admin"));
    }
    let start = f.write_count();
    let report = f
        .set_logged(&log, &[(team, ada.public_key(), "admin")])
        .await;
    assert_eq!(report["results"][0]["ok"], true, "{report}");
    let order: Vec<_> = f.write_order().into_iter().skip(start).collect();
    assert_eq!(
        order,
        [(9000, ada.public_key().to_hex()), (9000, gateway.to_hex())],
        "the person first"
    );
    let roles = f.roles(team);
    assert!(roles.contains(&(ada.public_key().to_hex(), "admin".into())));
    assert!(roles.contains(&(gateway.to_hex(), "member".into())));
}

#[tokio::test]
async fn an_unconfirmed_removal_stays_pending_and_converge_finishes_it() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let gateway = f.bound_gateway(&ada, true);
    let (_dir, log) = log();
    f.invite(&log, team, ada.public_key()).await;

    // The relay refuses every write: the person and gateway both stay.
    f.relay.lock().unwrap().refusal = Some("relay is busy".into());
    let report = f
        .set_logged(&log, &[(team, ada.public_key(), "absent")])
        .await;
    assert_eq!(report["results"][0]["ok"], false);
    let entry = log.entry(team, ada.public_key()).unwrap().unwrap();
    assert_eq!(entry.pending, InvitePendingState::Removing);
    assert_eq!(entry.gateways, vec![gateway]);

    // The person was removed by hand meanwhile; converge retries the gateway.
    f.relay.lock().unwrap().refusal = None;
    {
        let mut relay = f.relay.lock().unwrap();
        let roster = &mut relay
            .rosters
            .iter_mut()
            .find(|(id, _)| *id == team)
            .unwrap()
            .1;
        roster.retain(|t| t[1] != ada.public_key().to_hex());
    }
    let report = converge(&f.client, None, &log).await.unwrap();
    assert_eq!(report["results"][0]["removed"][0]["ok"], true, "{report}");
    assert!(!f.roles(team).iter().any(|(k, _)| *k == gateway.to_hex()));
    assert!(log.entry(team, ada.public_key()).unwrap().is_none());
}

#[test]
fn gateways_follow_people_by_the_table() {
    assert_eq!(gateway_target(Desired::Absent), None);
    assert_eq!(gateway_target(Desired::Member), Some(MemberRole::Member));
    assert_eq!(gateway_target(Desired::Admin), Some(MemberRole::Member));
    assert!(restricts(Some(MemberRole::Member), Desired::Absent));
    assert!(restricts(Some(MemberRole::Admin), Desired::Member));
    assert!(!restricts(Some(MemberRole::Member), Desired::Admin));
    assert!(!restricts(None, Desired::Member));
    // Guest: gateways become guests, before the person when it restricts.
    assert_eq!(gateway_target(Desired::Guest), Some(MemberRole::Guest));
    assert!(restricts(Some(MemberRole::Member), Desired::Guest));
    assert!(restricts(Some(MemberRole::Admin), Desired::Guest));
    assert!(!restricts(Some(MemberRole::Guest), Desired::Guest));
    assert!(!restricts(None, Desired::Guest));
    let _ = key();
}

#[test]
fn concurrent_puts_for_different_people_keep_every_entry() {
    let (_dir, log) = log();
    let path = log.path.clone();
    let channel = Uuid::new_v4();
    let handles: Vec<_> = (0..16)
        .map(|_| {
            let path = path.clone();
            std::thread::spawn(move || {
                InviteLog::at(path)
                    .put(Entry {
                        channel,
                        person: Keys::generate().public_key(),
                        gateways: vec![Keys::generate().public_key()],
                        pending: InvitePendingState::None,
                    })
                    .unwrap();
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(log.entries().unwrap().len(), 16, "no entry is lost");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[tokio::test]
async fn adding_a_guest_keeps_them_and_their_gateways_guests() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let gateway = f.bound_gateway(&ada, true);
    let (_dir, log) = log();
    let report = f
        .set_logged(&log, &[(team, ada.public_key(), "guest")])
        .await;
    assert_eq!(report["results"][0]["ok"], true, "{report}");
    let roles = f.roles(team);
    assert!(
        roles.contains(&(ada.public_key().to_hex(), "guest".into())),
        "{roles:?}"
    );
    assert!(
        roles.contains(&(gateway.to_hex(), "guest".into())),
        "{roles:?}"
    );
    // A retry keeps the guest a guest.
    let again = converge(&f.client, None, &log).await.unwrap();
    let roles = f.roles(team);
    assert!(
        roles.contains(&(ada.public_key().to_hex(), "guest".into())),
        "{again} {roles:?}"
    );
}

#[tokio::test]
async fn demoting_to_guest_makes_the_gateways_guests_first() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let gateway = f.bound_gateway(&ada, true);
    let (_dir, log) = log();
    f.invite(&log, team, ada.public_key()).await;
    let start = f.write_count();
    let report = f
        .set_logged(&log, &[(team, ada.public_key(), "guest")])
        .await;
    assert_eq!(report["results"][0]["ok"], true, "{report}");
    let order: Vec<_> = f.write_order().into_iter().skip(start).collect();
    assert_eq!(
        order.first().map(|(_, key)| key.clone()),
        Some(gateway.to_hex()),
        "gateway first"
    );
    let roles = f.roles(team);
    assert!(
        roles.contains(&(gateway.to_hex(), "guest".into())),
        "{roles:?}"
    );
    assert!(
        roles.contains(&(ada.public_key().to_hex(), "guest".into())),
        "{roles:?}"
    );
}

#[tokio::test]
async fn a_refused_demotion_to_guest_leaves_the_gateways_alone() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let gateway = f.bound_gateway(&ada, true);
    let (_dir, log) = log();
    f.invite(&log, team, ada.public_key()).await;
    // Without the relay advertising the gateway owner rule, guest is refused.
    f.relay.lock().unwrap().extensions.clear();
    let start = f.write_count();
    let report = f
        .set_logged(&log, &[(team, ada.public_key(), "guest")])
        .await;
    assert_eq!(report["results"][0]["ok"], false, "{report}");
    assert_eq!(f.write_count(), start, "nothing is written for anyone");
    let roles = f.roles(team);
    assert!(
        roles.contains(&(gateway.to_hex(), "member".into())),
        "{roles:?}"
    );
}

#[tokio::test]
async fn demoting_an_admin_keeps_their_member_gateways() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let gateway = f.bound_gateway(&ada, true);
    let (_dir, log) = log();
    f.invite(&log, team, ada.public_key()).await;
    f.set_logged(&log, &[(team, ada.public_key(), "admin")])
        .await;
    let start = f.write_count();

    let report = f
        .set_logged(&log, &[(team, ada.public_key(), "member")])
        .await;
    assert_eq!(report["results"][0]["ok"], true, "{report}");
    let order: Vec<_> = f.write_order().into_iter().skip(start).collect();
    assert_eq!(order, [(9000, ada.public_key().to_hex())], "person only");
    assert!(f.roles(team).contains(&(gateway.to_hex(), "member".into())));
    assert_eq!(
        log.entry(team, ada.public_key()).unwrap().unwrap().gateways,
        vec![gateway]
    );
}

#[tokio::test]
async fn an_invite_whose_gateway_lookup_fails_stays_pending_without_a_logged_gateway() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let gateway = f.bound_gateway(&ada, true);
    let (_dir, log) = log();
    f.relay.lock().unwrap().heads_fail = Some(ada.public_key());

    let first = invite(
        &f.client,
        f.owner.public_key(),
        Acting::Owner,
        &log,
        team,
        ada.public_key(),
        Some(Desired::Member),
    )
    .await;
    assert!(first.is_err(), "the lookup failure propagates: {first:?}");
    assert!(
        f.roles(team)
            .contains(&(ada.public_key().to_hex(), "member".into())),
        "{:?} {first:?}",
        f.roles(team)
    );
    let entry = log.entry(team, ada.public_key()).unwrap().unwrap();
    assert!(
        entry.pending == InvitePendingState::Invited && entry.gateways.is_empty(),
        "{entry:?}"
    );

    // Converge finishes the gateway once reads work again.
    f.relay.lock().unwrap().heads_fail = None;
    converge(&f.client, None, &log).await.unwrap();
    assert!(f.roles(team).contains(&(gateway.to_hex(), "member".into())));
    let entry = log.entry(team, ada.public_key()).unwrap().unwrap();
    assert!(entry.pending == InvitePendingState::None && entry.gateways == vec![gateway]);
}

#[test]
fn a_delegated_plan_never_turns_a_guest_gateway_into_a_member() {
    // Finding: the guest target became a member target for a delegated key.
    let (owner, id) = (key(), Uuid::new_v4());
    let (gateway, person) = (key(), key());
    let all: Permissions = Permission::ALL.into_iter().collect();
    for members in [
        vec![(owner, MemberRole::Owner), (person, MemberRole::Guest)],
        vec![
            (owner, MemberRole::Owner),
            (person, MemberRole::Guest),
            (gateway, MemberRole::Member),
        ],
    ] {
        let mut snapshot = super::super::channel_members::tests::delegated_snapshot(
            owner,
            id,
            members,
            vec![gateway, person],
            all,
        );
        assert_eq!(
            plan_gateway(&snapshot, id, &gateway, Some(MemberRole::Guest)),
            Err(Reason::GuestFromSetup),
            "a delegated key sends no write that would leave a posting gateway"
        );
        // The owner's own key still plans it.
        snapshot.acting = Acting::Owner;
        assert!(matches!(
            plan_gateway(&snapshot, id, &gateway, Some(MemberRole::Guest)),
            Ok(Some(Write::Put(MemberRole::Guest)))
        ));
    }
}

#[tokio::test]
async fn a_removed_person_with_an_unfinished_invite_is_not_added_back() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let gateway = f.bound_gateway(&ada, true);
    let (_dir, log) = log();
    f.relay.lock().unwrap().heads_fail = Some(ada.public_key());
    let first = invite(
        &f.client,
        f.owner.public_key(),
        Acting::Owner,
        &log,
        team,
        ada.public_key(),
        Some(Desired::Member),
    )
    .await;
    assert!(first.is_err(), "{first:?}");
    assert_eq!(
        log.entry(team, ada.public_key()).unwrap().unwrap().pending,
        InvitePendingState::Invited
    );

    f.relay.lock().unwrap().heads_fail = None;
    let report = f
        .set_logged(&log, &[(team, ada.public_key(), "absent")])
        .await;
    assert_eq!(report["results"][0]["ok"], true, "{report}");
    assert!(
        log.entry(team, ada.public_key()).unwrap().is_none(),
        "the removal ends the unfinished invite"
    );
    converge(&f.client, None, &log).await.unwrap();
    let roles = f.roles(team);
    assert!(
        !roles
            .iter()
            .any(|(key, _)| *key == ada.public_key().to_hex()),
        "{roles:?}"
    );
    assert!(
        !roles.iter().any(|(key, _)| *key == gateway.to_hex()),
        "{roles:?}"
    );
}

#[tokio::test]
async fn converge_drops_an_unfinished_invite_for_a_person_no_longer_in_the_channel() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let gateway = f.bound_gateway(&ada, true);
    let (_dir, log) = log();
    // A pending invite whose person is not in the channel, for example one
    // removed by another client before this log saw it.
    log.update(team, ada.public_key(), |entry| {
        entry.pending = InvitePendingState::Invited;
    })
    .unwrap();
    let report = converge(&f.client, None, &log).await.unwrap();
    assert_eq!(report["results"][0]["skipped"], "not_a_member", "{report}");
    assert!(log.entry(team, ada.public_key()).unwrap().is_none());
    let roles = f.roles(team);
    assert!(
        !roles
            .iter()
            .any(|(key, _)| *key == ada.public_key().to_hex() || *key == gateway.to_hex()),
        "{roles:?}"
    );
}

#[tokio::test]
async fn gateway_without_member_grant_can_only_converge_an_idle_log() {
    let f = Fixture::new().await;
    let owner = Some(key());
    let (_dir, log) = log();
    let team = f.channel("team", "stream", false, "owner");
    let person = key();
    let idle = json!({"results": []});
    assert_eq!(converge(&f.client, owner, &log).await.unwrap(), idle);
    log.update(team, person, |entry| entry.gateways.push(key()))
        .unwrap();
    assert_eq!(converge(&f.client, owner, &log).await.unwrap(), idle);
    for pending in [InvitePendingState::Invited, InvitePendingState::Removing] {
        log.update(team, person, |entry| {
            entry.pending = pending;
        })
        .unwrap();
        let before = fs::read(&log.path).unwrap();
        let error = converge(&f.client, owner, &log).await.unwrap_err();
        assert!(matches!(error, CliError::Auth(_)), "{error}");
        assert_eq!(fs::read(&log.path).unwrap(), before);
    }
    fs::write(&log.path, "{").unwrap();
    assert!(converge(&f.client, owner, &log).await.is_err());
}

#[test]
fn invite_pending_state_roundtrips_and_resolves_legacy_overlap() {
    let channel = Uuid::new_v4();
    let person = key();
    let gw = key();

    for (state, expected_remove, expected_invite) in [
        (InvitePendingState::None, false, false),
        (InvitePendingState::Invited, false, true),
        (InvitePendingState::Removing, true, false),
        (InvitePendingState::RemovingAndInvited, true, true),
    ] {
        let entry = Entry {
            channel,
            person,
            gateways: vec![gw],
            pending: state,
        };
        let encoded = serde_json::to_value(&entry).unwrap();
        assert_eq!(encoded["pending_remove"], expected_remove);
        assert_eq!(encoded["invite_pending"], expected_invite);
        let decoded: Entry = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, entry);
    }

    // Starting an invite over a pending removal preserves removal precedence
    // until the person write succeeds.
    assert_eq!(
        InvitePendingState::Removing.with_invite_started(),
        InvitePendingState::RemovingAndInvited
    );
    assert_eq!(
        InvitePendingState::None.with_invite_started(),
        InvitePendingState::Invited
    );

    // Missing flags default cleanly to None.
    let minimal: Entry = serde_json::from_value(json!({
        "channel": channel,
        "person": person,
        "gateways": [],
    }))
    .unwrap();
    assert_eq!(minimal.pending, InvitePendingState::None);
}

#[tokio::test]
async fn converge_removes_recorded_gateway_after_crash_between_invite_log_and_send() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let gateway = f.bound_gateway(&ada, true);
    let (_dir, log) = log();

    // First invite Ada + her gateway so the gateway is genuinely a channel member.
    let report = f.invite(&log, team, ada.public_key()).await;
    assert_eq!(report["ok"], true, "{report}");
    assert!(f.roles(team).iter().any(|(k, _)| *k == gateway.to_hex()));

    // Remove Ada from the channel while her gateway remains in the channel,
    // then simulate a prior pending removal followed by a new invite that wrote
    // its intent (`with_invite_started`) and crashed before `send` executed.
    crate::commands::paseo::channels::remove_member(&f.client, team, &ada.public_key().to_hex())
        .await
        .unwrap();
    log.update(team, ada.public_key(), |entry| {
        entry.pending = InvitePendingState::Removing.with_invite_started();
    })
    .unwrap();
    assert_eq!(
        log.entry(team, ada.public_key()).unwrap().unwrap().pending,
        InvitePendingState::RemovingAndInvited
    );

    let report = converge(&f.client, None, &log).await.unwrap();
    assert_eq!(report["results"].as_array().unwrap().len(), 1, "{report}");
    assert_eq!(report["results"][0]["removed"][0]["status"], "removed");
    let roles = f.roles(team);
    assert!(
        !roles.iter().any(|(k, _)| *k == gateway.to_hex()),
        "converge must remove the recorded gateway instead of dropping the removal: {roles:?}"
    );
    assert!(log.entry(team, ada.public_key()).unwrap().is_none());
}

#[test]
fn invite_log_refuses_growing_past_limit_and_allows_shrinking_oversized_logs() {
    let (_dir, log) = log();
    let ch = Uuid::new_v4();
    let person = key();
    let small = LogFile {
        version: LOG_VERSION,
        entries: vec![Entry {
            channel: ch,
            person,
            gateways: vec![key()],
            pending: InvitePendingState::None,
        }],
    };
    let small_len = serde_json::to_vec(&small).unwrap().len();

    let large = LogFile {
        version: LOG_VERSION,
        entries: vec![Entry {
            channel: ch,
            person,
            gateways: (0..8).map(|_| key()).collect(),
            pending: InvitePendingState::None,
        }],
    };
    let large_len = serde_json::to_vec(&large).unwrap().len();
    let limit = small_len + 32;
    assert!(large_len > limit);

    // Normal writes within limit succeed; a write crossing the limit is
    // rejected before replacing the last readable file.
    log.write_with_limit(&small, limit).unwrap();
    let err = log.write_with_limit(&large, limit).unwrap_err();
    assert!(err.to_string().contains("exceeds size limit"), "{err}");
    assert_eq!(log.read_with_limit(limit).unwrap().entries.len(), 1);
    assert_eq!(
        log.read_with_limit(limit).unwrap().entries[0]
            .gateways
            .len(),
        1
    );

    // Simulate a pre-existing oversized log written before the cap existed:
    // it can still be read within the recovery cap, refuses non-shrinking
    // writes, and permits strictly shrinking writes until back under limit.
    let oversized_bytes = serde_json::to_vec(&large).unwrap();
    fs::write(&log.path, &oversized_bytes).unwrap();
    let loaded = log.read_with_limit(large_len * 2).unwrap();
    assert_eq!(loaded.entries[0].gateways.len(), 8);

    // Same-size / non-shrinking rewrite is rejected.
    assert!(log.write_with_limit(&large, limit).is_err());

    // Shrinking rewrite (even if still > limit) is permitted for recovery.
    let shrunk = LogFile {
        version: LOG_VERSION,
        entries: vec![Entry {
            channel: ch,
            person,
            gateways: large.entries[0].gateways[..5].to_vec(),
            pending: InvitePendingState::None,
        }],
    };
    assert!(serde_json::to_vec(&shrunk).unwrap().len() > limit);
    log.write_with_limit(&shrunk, limit).unwrap();
    assert_eq!(
        log.read_with_limit(large_len * 2).unwrap().entries[0]
            .gateways
            .len(),
        5
    );

    // Reading past the hard read ceiling still fails closed.
    assert!(log.read_with_limit(limit).is_err());
}

#[tokio::test]
async fn converge_resumes_pending_removal_and_shrinks_oversized_invite_log() {
    let f = Fixture::new().await;
    let team = f.channel("team", "stream", false, "owner");
    let ada = f.invitee("Ada");
    let gateway = f.bound_gateway(&ada, true);
    let (_dir, base_log) = log();

    // Invite Ada + her gateway so the gateway is genuinely a channel member,
    // then remove Ada while leaving her gateway behind.
    let report = f.invite(&base_log, team, ada.public_key()).await;
    assert_eq!(report["ok"], true, "{report}");
    assert!(f.roles(team).iter().any(|(k, _)| *k == gateway.to_hex()));
    crate::commands::paseo::channels::remove_member(&f.client, team, &ada.public_key().to_hex())
        .await
        .unwrap();

    // Seed an already-oversized log with Ada's entry marked `Removing` plus
    // extra filler entries so the file starts above `max_write_bytes` while
    // staying below `max_read_bytes`.
    let oversized = LogFile {
        version: LOG_VERSION,
        entries: vec![
            Entry {
                channel: team,
                person: ada.public_key(),
                gateways: vec![gateway],
                pending: InvitePendingState::Removing,
            },
            Entry {
                channel: Uuid::new_v4(),
                person: key(),
                gateways: (0..4).map(|_| key()).collect(),
                pending: InvitePendingState::None,
            },
        ],
    };
    let initial_bytes = serde_json::to_vec(&oversized).unwrap();
    fs::write(&base_log.path, &initial_bytes).unwrap();
    let tight_limit = initial_bytes.len() - 64;
    let log = base_log.with_limits(tight_limit, initial_bytes.len() * 2);

    // `converge` resumes the `Removing` entry without stalling on the size
    // cap, removes the gateway on the relay, and shrinks the on-disk log.
    let report = converge(&f.client, None, &log).await.unwrap();
    assert_eq!(
        report["results"][0]["removed"][0]["status"], "removed",
        "{report}"
    );
    assert!(
        !f.roles(team).iter().any(|(k, _)| *k == gateway.to_hex()),
        "gateway must be removed even when the log started oversized"
    );
    assert!(log.entry(team, ada.public_key()).unwrap().is_none());
    let after_bytes = fs::read(&log.path).unwrap();
    assert!(
        after_bytes.len() < initial_bytes.len(),
        "log must shrink after completing pending removal ({} -> {})",
        initial_bytes.len(),
        after_bytes.len()
    );
}
