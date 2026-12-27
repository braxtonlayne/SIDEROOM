//! Sign-in history on every sign-in route, pending changes that die with the password, and
//! the "This wasn't me" link that restores an old address (D-1089) including its abuse cases.

use super::*;
use sr_auth::email_token::EmailTokenPurpose;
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
    assert_eq!(h.account(1).email, "new@x.test");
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
