//! Sign-in history on every sign-in route, pending changes that die with the password, and
//! the "This wasn't me" link that restores an old address (D-1089) including its abuse cases.

use super::*;
use sr_auth::{
    email_token::{EmailToken, EmailTokenPurpose},
    store::{EmailChangeRequest, held_address},
};
use std::net::IpAddr;

const HOME: &str = "198.51.100.1";

fn at(ip: &str) -> Option<IpAddr> {
    Some(ip.parse().unwrap())
}

fn alice(h: &H) {
    h.add_account(1, "alice", "alice@x.test", AccountState::Active);
}

async fn password_login(h: &H, login: &str, password: &str) -> Resp {
    h.post(
        "/api/v1/sr/auth/login",
        json!({"login": login, "password": password}),
    )
    .send()
    .await
}

/// Failures are written off the request path, so give them a moment.
async fn history_of(h: &H, account: i64, rows: usize) -> Vec<(Option<IpAddr>, bool)> {
    for _ in 0..200 {
        if h.store.login_events(account).len() >= rows {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    h.store.login_events(account)
}

async fn use_link(h: &H, token: &str) -> Resp {
    h.post("/api/v1/sr/auth/email/cancel", json!({"token": token}))
        .send()
        .await
}

/// Request a change to `email` and confirm it. `sent` is the number of mails before the call.
/// Returns the tokens of the two "This wasn't me" links mailed to the replaced address: the
/// one sent with the request, then the one sent on completion.
async fn complete_change(h: &H, session: &str, email: &str, sent: usize) -> (String, String) {
    h.clock.advance_ms(61_000);
    let r = change_to(h, session, email, None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{:?}", r.body);
    let mails = h.wait_mail(sent + 2).await;
    let confirm = link_token(&mails[sent], "/verify-email/");
    let with_request = cancel_token(&mails[sent + 1]);
    let done = h
        .post("/api/v1/sr/auth/verify-email", json!({"token": confirm}))
        .send()
        .await;
    assert_eq!(done.status, StatusCode::NO_CONTENT, "{:?}", done.body);
    let mails = h.wait_mail(sent + 3).await;
    (with_request, cancel_token(&mails[sent + 2]))
}

// ---- sign-in history ---------------------------------------------------------

#[tokio::test]
async fn password_sign_ins_and_refusals_are_recorded_for_known_accounts_only() {
    let h = harness();
    alice(&h);
    assert_eq!(
        password_login(&h, "nobody", PW).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        password_login(&h, "alice", "wrong password").await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(history_of(&h, 1, 1).await, vec![(at(HOME), false)]);
    h.login("alice").await;
    assert_eq!(
        history_of(&h, 1, 2).await,
        vec![(at(HOME), false), (at(HOME), true)]
    );
}

#[tokio::test]
async fn a_blocked_account_signing_in_is_recorded_as_refused() {
    let h = harness();
    h.add_account(1, "alice", "alice@x.test", AccountState::PlatformBanned);
    assert_ne!(
        password_login(&h, "alice", PW).await.status,
        StatusCode::OK
    );
    assert_eq!(history_of(&h, 1, 1).await, vec![(at(HOME), false)]);
}

#[tokio::test]
async fn only_the_address_the_proxy_appended_is_recorded() {
    let h = harness();
    alice(&h);
    let body = json!({"login": "alice", "password": PW});
    // The client wrote the first entry itself; the proxy appended the last.
    let r = h
        .post("/api/v1/sr/auth/login", body.clone())
        .ip("203.0.113.9, 198.51.100.4")
        .send()
        .await;
    assert_eq!(r.status, StatusCode::OK);
    // Something that is no address is stored as none.
    let r = h
        .post("/api/v1/sr/auth/login", body)
        .ip("not-an-address")
        .send()
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        h.store.login_events(1),
        vec![(at("198.51.100.4"), true), (None, true)]
    );
}

#[tokio::test]
async fn a_failed_history_write_never_blocks_a_sign_in() {
    let h = harness();
    alice(&h);
    h.store.break_login_history();
    h.login("alice").await;
    assert!(h.store.login_events(1).is_empty());
}

#[tokio::test]
async fn second_factor_login_link_and_register_sign_ins_are_recorded() {
    let h = harness();
    alice(&h);
    let s = h.login("alice").await;
    let (secret, _) = enrol_totp(&h, &s).await;
    h.clock.advance_ms(61_000);
    let mfa = login_expecting_mfa(&h).await;
    let wrong = h
        .post("/api/v1/sr/auth/2fa", totp_body("000000"))
        .cookie("sr_mfa", &mfa)
        .send()
        .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    assert_eq!(history_of(&h, 1, 2).await.len(), 2);
    let code = totp::current_code(&secret, "SIDE ROOM", "alice", h.now()).unwrap();
    let ok = h
        .post("/api/v1/sr/auth/2fa", totp_body(&code))
        .cookie("sr_mfa", &mfa)
        .send()
        .await;
    assert_eq!(ok.status, StatusCode::OK, "{:?}", ok.body);
    assert_eq!(
        history_of(&h, 1, 3).await,
        vec![(at(HOME), true), (at(HOME), false), (at(HOME), true)]
    );

    let link = issue_token(&h, 1, EmailTokenPurpose::LoginLink).await;
    let r = h
        .post("/api/v1/sr/auth/login-link", json!({ "token": link }))
        .send()
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(h.store.login_events(1).len(), 4);

    let code = h.issuer_with_invite(2, 3);
    let r = h
        .post(
            "/api/v1/sr/register",
            reg_body(&code, "newbie", "newbie@x.test"),
        )
        .send()
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let id: i64 = r.body["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(h.store.login_events(id), vec![(at(HOME), true)]);
}

#[tokio::test]
async fn discord_sign_in_is_recorded() {
    let h = discord_harness();
    h.add_account(7, "sam", "sam@example.org", AccountState::Active);
    h.store.link_discord(7, 70, "d-7", 0).await.unwrap();
    discord_sign_in(&h, "d-7", None).await;
    assert_eq!(h.store.login_events(7), vec![(at("198.51.100.7"), true)]);
}

// ---- a pending change dies with the password --------------------------------

/// Start a change and return its confirmation token.
async fn pending_change(h: &H, session: &str) -> String {
    let r = change_to(h, session, "attacker@x.test", None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{:?}", r.body);
    link_token(&h.wait_mail(2).await[0], "/verify-email/")
}

async fn assert_dead(h: &H, confirm: &str) {
    let late = h
        .post("/api/v1/sr/auth/verify-email", json!({"token": confirm}))
        .send()
        .await;
    assert_eq!(late.status, StatusCode::BAD_REQUEST);
    assert_eq!(h.account(1).email, "alice@x.test");
}

#[tokio::test]
async fn changing_the_password_voids_a_pending_email_change() {
    let h = harness();
    alice(&h);
    let s = h.login("alice").await;
    let confirm = pending_change(&h, &s).await;
    let r = h
        .post(
            "/api/v1/sr/auth/password",
            json!({"current_password": PW, "new_password": NEW_PW}),
        )
        .session(&s)
        .send()
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{:?}", r.body);
    assert_dead(&h, &confirm).await;
}

#[tokio::test]
async fn resetting_the_password_voids_a_pending_email_change() {
    let h = harness();
    alice(&h);
    let s = h.login("alice").await;
    let confirm = pending_change(&h, &s).await;
    let reset = issue_token(&h, 1, EmailTokenPurpose::ResetPassword).await;
    let r = h
        .post(
            "/api/v1/sr/auth/reset",
            json!({"token": reset, "password": NEW_PW}),
        )
        .send()
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{:?}", r.body);
    assert_dead(&h, &confirm).await;
}

#[tokio::test]
async fn signing_out_everywhere_voids_a_pending_email_change() {
    let h = harness();
    alice(&h);
    let s = h.login("alice").await;
    let confirm = pending_change(&h, &s).await;
    let r = h
        .post("/api/v1/sr/auth/logout-all", json!({}))
        .session(&s)
        .send()
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{:?}", r.body);
    assert_dead(&h, &confirm).await;
}

// ---- "This wasn't me" restores the old address: abuse cases (D-1089) ---------

#[tokio::test]
async fn an_attacker_who_changes_the_address_twice_cannot_beat_the_first_link() {
    let h = harness();
    alice(&h);
    let s = h.login("alice").await;
    let (first, _) = complete_change(&h, &s, "bad1@x.test", 0).await;
    let (_, attackers) = complete_change(&h, &s, "bad2@x.test", 3).await;
    // And leaves a third change pending, which must not turn the link into a mere cancel.
    h.clock.advance_ms(61_000);
    assert_eq!(
        change_to(&h, &s, "bad3@x.test", None).await.status,
        StatusCode::NO_CONTENT
    );
    let pending = link_token(&h.wait_mail(8).await[6], "/verify-email/");

    let r = use_link(&h, &first).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["outcome"], "restored");
    assert_eq!(h.account(1).email, "alice@x.test");
    assert!(h.account(1).email_verified);
    // The password the attacker knows, their sessions and their newer links are all dead.
    assert_eq!(
        password_login(&h, "alice", PW).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.get("/api/v1/sr/auth/sessions")
            .session(&s)
            .send()
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        use_link(&h, &attackers).await.status,
        StatusCode::BAD_REQUEST
    );
    let late = h
        .post("/api/v1/sr/auth/verify-email", json!({"token": pending}))
        .send()
        .await;
    assert_eq!(late.status, StatusCode::BAD_REQUEST);
    assert_eq!(h.account(1).email, "alice@x.test");
}

#[tokio::test]
async fn an_attackers_link_used_first_does_not_void_the_owners() {
    let h = harness();
    alice(&h);
    let s = h.login("alice").await;
    let (_, owners) = complete_change(&h, &s, "bad1@x.test", 0).await;
    let (_, attackers) = complete_change(&h, &s, "bad2@x.test", 3).await;
    // The attacker moves the address back to their first one with their own link.
    let r = use_link(&h, &attackers).await;
    assert_eq!(r.body["outcome"], "restored", "{:?}", r.body);
    assert_eq!(h.account(1).email, "bad1@x.test");
    let r = use_link(&h, &owners).await;
    assert_eq!(r.body["outcome"], "restored", "{:?}", r.body);
    assert_eq!(h.account(1).email, "alice@x.test");
}

#[tokio::test]
async fn a_restore_link_works_once_and_for_seven_days() {
    let h = harness();
    alice(&h);
    let s = h.login("alice").await;
    let (with_request, done) = complete_change(&h, &s, "new@x.test", 0).await;
    h.clock.advance_ms(7 * 86_400_000);
    for token in [&with_request, &done] {
        assert_eq!(use_link(&h, token).await.status, StatusCode::BAD_REQUEST);
    }
    assert_eq!(h.account(1).email, "new@x.test");

    let h = harness();
    alice(&h);
    let s = h.login("alice").await;
    let (_, done) = complete_change(&h, &s, "new@x.test", 0).await;
    assert_eq!(use_link(&h, &done).await.status, StatusCode::OK);
    assert_eq!(use_link(&h, &done).await.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_old_address_held_by_someone_else_is_not_taken_from_them() {
    let h = harness();
    alice(&h);
    let s = h.login("alice").await;
    let (_, done) = complete_change(&h, &s, "new@x.test", 0).await;
    h.add_account(2, "bobby", "alice@x.test", AccountState::Active);
    let reset = issue_token(&h, 1, EmailTokenPurpose::ResetPassword).await;

    let r = use_link(&h, &done).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["outcome"], "address_taken");
    assert!(r.body.get("email").is_none());
    // The attacker's address is gone: an unverified placeholder nothing can reach.
    assert_eq!(h.account(1).email, held_address(1));
    assert!(!h.account(1).email_verified);
    assert_eq!(h.account(2).email, "alice@x.test");
    // Everything except the restore still happened.
    assert_eq!(h.account(1).password_hash, "!");
    assert_eq!(
        h.get("/api/v1/sr/auth/sessions")
            .session(&s)
            .send()
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let r = h
        .post(
            "/api/v1/sr/auth/reset",
            json!({"token": reset, "password": NEW_PW}),
        )
        .send()
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // "Forgot password" gives the attacker nothing, under their address or the placeholder.
    let mails = h.mailer.sent().len();
    for email in ["new@x.test".to_owned(), held_address(1)] {
        h.clock.advance_ms(61_000);
        let r = h
            .post("/api/v1/sr/auth/forgot", json!({ "email": email }))
            .send()
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT);
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(h.mailer.sent().len(), mails);
    assert_eq!(
        password_login(&h, &held_address(1), PW).await.status,
        StatusCode::UNAUTHORIZED
    );
    // Staff can give the account an address again.
    assert!(h.store.set_email(1, "operator@x.test").await.unwrap());
}

#[tokio::test]
async fn an_address_that_was_never_verified_cannot_take_the_account_back() {
    // A mistyped address at sign-up belongs to a stranger; their link may sign devices out,
    // never move the account to them.
    let h = harness();
    alice(&h);
    let mut account = h.account(1);
    account.email_verified = false;
    h.store.add_account(account);
    let s = h.login("alice").await;
    let (_, done) = complete_change(&h, &s, "right@x.test", 0).await;
    // The notice to the unverified address promises no restore.
    let notice = &h.mailer.sent()[1];
    assert!(notice.text.contains("cannot put this address back"));
    let r = use_link(&h, &done).await;
    assert_eq!(r.body["outcome"], "signed_out", "{:?}", r.body);
    assert_eq!(h.account(1).email, "right@x.test");
    assert_ne!(h.account(1).password_hash, "!");
}

#[tokio::test]
async fn a_staff_change_link_only_signs_devices_out() {
    let h = harness();
    alice(&h);
    let s = h.login("alice").await;
    let token = issue_token(&h, 1, EmailTokenPurpose::CancelEmailChange).await;
    h.store.set_email(1, "staffset@x.test").await.unwrap();
    let r = use_link(&h, &token).await;
    assert_eq!(r.body["outcome"], "signed_out", "{:?}", r.body);
    assert_eq!(h.account(1).email, "staffset@x.test");
    assert_eq!(
        h.get("/api/v1/sr/auth/sessions")
            .session(&s)
            .send()
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_banned_account_cannot_move_its_address_back() {
    let h = harness();
    alice(&h);
    let s = h.login("alice").await;
    let (_, done) = complete_change(&h, &s, "new@x.test", 0).await;
    h.store.set_state(1, AccountState::PlatformBanned);
    assert_eq!(use_link(&h, &done).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(h.account(1).email, "new@x.test");
}

// ---- confirm against restore, and what a restore removes (D-1110) ------------

/// Ask for a change to `new` as the holder of the account's first session, without the pages'
/// second-factor prompt. Returns the confirmation token and the undo link of the old address.
async fn request_change(h: &H, new: &str) -> (String, String) {
    let session_id = h.store.list_sessions(1, 0).await.unwrap()[0].id;
    let change = EmailToken::generate(EmailTokenPurpose::ChangeEmail).unwrap();
    let undo = EmailToken::generate(EmailTokenPurpose::RevertEmailChange).unwrap();
    let account = h.account(1);
    let expires_at = h.now() as i64 + 3600;
    let request = EmailChangeRequest {
        user_id: 1,
        session_id,
        old_email: &account.email,
        old_verified: true,
        new_email: new,
        hash: change.hash(),
        expires_at,
        undo_hash: undo.hash(),
        undo_expires_at: expires_at,
    };
    assert!(h.store.email_change_request(&request).await.unwrap());
    (change.expose().to_owned(), undo.expose().to_owned())
}

async fn confirm(h: &H, token: &str) -> StatusCode {
    h.post("/api/v1/sr/auth/verify-email", json!({ "token": token }))
        .send()
        .await
        .status
}

#[tokio::test]
async fn a_restore_that_wins_the_race_leaves_the_confirmation_dead() {
    let h = harness();
    alice(&h);
    h.login("alice").await;
    let (change, undo) = request_change(&h, "bad@x.test").await;
    assert_eq!(use_link(&h, &undo).await.body["outcome"], "cancelled");
    assert_eq!(confirm(&h, &change).await, StatusCode::BAD_REQUEST);
    assert_eq!(h.account(1).email, "alice@x.test");
}

#[tokio::test]
async fn a_confirmation_that_wins_the_race_is_restored() {
    let h = harness();
    alice(&h);
    h.login("alice").await;
    let (change, undo) = request_change(&h, "bad@x.test").await;
    assert_eq!(confirm(&h, &change).await, StatusCode::NO_CONTENT);
    assert_eq!(use_link(&h, &undo).await.body["outcome"], "restored");
    assert_eq!(h.account(1).email, "alice@x.test");
}

#[tokio::test]
async fn a_request_still_in_flight_after_a_restore_stores_nothing() {
    let h = harness();
    alice(&h);
    h.login("alice").await;
    let session_id = h.store.list_sessions(1, 0).await.unwrap()[0].id;
    let (change, undo) = request_change(&h, "bad@x.test").await;
    assert_eq!(confirm(&h, &change).await, StatusCode::NO_CONTENT);
    assert_eq!(use_link(&h, &undo).await.status, StatusCode::OK);

    let late = EmailToken::generate(EmailTokenPurpose::ChangeEmail).unwrap();
    let late_undo = EmailToken::generate(EmailTokenPurpose::RevertEmailChange).unwrap();
    let expires_at = h.now() as i64 + 3600;
    let request = EmailChangeRequest {
        user_id: 1,
        session_id,
        old_email: "alice@x.test",
        old_verified: true,
        new_email: "bad2@x.test",
        hash: late.hash(),
        expires_at,
        undo_hash: late_undo.hash(),
        undo_expires_at: expires_at,
    };
    assert!(!h.store.email_change_request(&request).await.unwrap());
    assert_eq!(confirm(&h, late.expose()).await, StatusCode::BAD_REQUEST);
}

async fn authenticator(h: &H) {
    h.store.totp_put_pending(1, &[7; 20]).await.unwrap();
    h.store.totp_confirm(1, 1).await.unwrap();
}

async fn recovery_codes(h: &H) {
    let code = EmailToken::generate(EmailTokenPurpose::LoginLink).unwrap();
    h.store
        .recovery_replace_all(1, &[code.hash()])
        .await
        .unwrap();
}

async fn attacker_adds_sign_in_methods(h: &H) {
    h.store
        .passkey_insert(crate::routes::auth::store::PasskeyRecord {
            id: 71,
            account_id: 1,
            credential_id: vec![7; 16],
            cose_key: vec![1, 2, 3],
            alg: -7,
            sign_count: 0,
            backup_eligible: false,
            backup_state: false,
            aaguid: vec![0; 16],
            name: "Key".into(),
            created_at: 0,
            last_used_at: None,
        })
        .await
        .unwrap();
    h.store.link_discord(1, 70, "d-bad", 0).await.unwrap();
    let device = EmailToken::generate(EmailTokenPurpose::LoginLink).unwrap();
    h.store
        .trusted_device_put(1, &device.hash(), None, h.now() as i64 + 3600)
        .await
        .unwrap();
}

async fn assert_attacker_methods_gone(h: &H) {
    assert!(h.store.passkey_list(1).await.unwrap().is_empty());
    assert!(!h.store.discord_linked(1).await.unwrap());
    assert!(h.store.find_by_discord("d-bad").await.unwrap().is_none());
    let now = h.now() as i64;
    let trusted = h.store.trusted_devices_list(1, now).await.unwrap();
    assert!(trusted.is_empty());
}

#[tokio::test]
async fn a_restore_keeps_older_two_factor_and_removes_every_newer_way_in() {
    let h = harness();
    alice(&h);
    h.login("alice").await;
    // The owner's authenticator predates the change; new recovery codes do not.
    authenticator(&h).await;
    let (change, undo) = request_change(&h, "bad@x.test").await;
    attacker_adds_sign_in_methods(&h).await;
    recovery_codes(&h).await;
    assert_eq!(confirm(&h, &change).await, StatusCode::NO_CONTENT);
    assert_eq!(use_link(&h, &undo).await.body["outcome"], "restored");

    assert_attacker_methods_gone(&h).await;
    assert!(h.store.totp_get(1).await.unwrap().is_some());
    assert!(h.store.recovery_list_unused(1).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_restore_removes_an_authenticator_enrolled_after_the_request() {
    let h = harness();
    alice(&h);
    h.login("alice").await;
    recovery_codes(&h).await;
    let (change, undo) = request_change(&h, "bad@x.test").await;
    authenticator(&h).await;
    assert_eq!(confirm(&h, &change).await, StatusCode::NO_CONTENT);
    assert_eq!(use_link(&h, &undo).await.body["outcome"], "restored");

    assert!(h.store.totp_get(1).await.unwrap().is_none());
    assert_eq!(h.store.recovery_list_unused(1).await.unwrap().len(), 1);
}
