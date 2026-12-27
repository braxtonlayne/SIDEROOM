//! p116 #22 and #198 (D-1063): nobody opens or acts on a case about themselves. Run with a scratch Postgres
//! that may CREATE DATABASE:
//! `SR_TEST_DATABASE_URL=postgres://... cargo test -p sr-moderation --test self_cases -- --ignored --test-threads=1`

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI64, Ordering},
};

use async_trait::async_trait;
use sqlx::PgPool;
use sr_admin::Caller;
use sr_core::PlatformPermissions as P;
use sr_db::{
    accounts::{self, NewAccount},
    testing::TestDb,
};
use sr_moderation::{
    ModError, Moderation, SubjectNotifier, Transition,
    model::{
        CaseFilter, CaseState, NewNotice, NewReport, ReportCategory, Routing, TakedownKind,
        TargetKind, Who,
    },
};

static SEQ: AtomicI64 = AtomicI64::new(0);

fn uid() -> i64 {
    let base = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0);
    base * 1000 + SEQ.fetch_add(1, Ordering::Relaxed) % 1000
}

#[derive(Default)]
struct Dms(Mutex<Vec<String>>);

#[async_trait]
impl SubjectNotifier for Dms {
    async fn system_dm(&self, _to: i64, text: &str) -> bool {
        self.0.lock().unwrap().push(text.to_owned());
        true
    }
}

async fn account(pool: &PgPool, name: &str) -> i64 {
    let id = uid();
    let ok = accounts::create_account(
        pool,
        &NewAccount {
            id,
            person_id: uid(),
            username: name,
            display_name: None,
            email: &format!("{name}@example.test"),
            password_hash: "x",
            state: "active",
            email_verified: true,
            initial_credits: 0,
            flags: 0,
        },
        uid(),
    )
    .await
    .unwrap();
    assert!(ok);
    id
}

async fn exec(pool: &PgPool, sql: &'static str, binds: &[i64]) {
    let mut q = sqlx::query(sql);
    for b in binds {
        q = q.bind(*b);
    }
    q.execute(pool).await.unwrap();
}

/// A staff server owned by `owner`, so the staff list has somebody in it.
async fn staff_server(pool: &PgPool, owner: i64) {
    exec(
        pool,
        "INSERT INTO guilds (id, name, owner_id, is_staff_guild) VALUES ($1, 'Staff', $2, TRUE)",
        &[uid(), owner],
    )
    .await;
}

fn staff(user_id: i64) -> Caller {
    Caller {
        user_id,
        permissions: P::MANAGE_CASES | P::STAFF_BASIC,
        is_owner: false,
        ip: Some("127.0.0.1".into()),
    }
}

fn about(account: i64) -> NewReport {
    NewReport {
        target_kind: TargetKind::User,
        target_id: account,
        channel_id: None,
        guild_id: None,
        category: ReportCategory::Harassment,
        note: "what the reporter wrote".into(),
        moderators_may_see_name: true,
    }
}

async fn the_case(pool: &PgPool) -> (i64, String) {
    sqlx::query_as("SELECT id, routing FROM moderation_cases")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn all() -> CaseFilter {
    CaseFilter {
        limit: 50,
        ..Default::default()
    }
}

fn dismiss() -> Transition {
    Transition {
        to: CaseState::Dismissed,
        outcome: Some("nothing to see".into()),
        reporter_line: None,
    }
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn staff_never_find_a_case_about_themselves() {
    let db = TestDb::new().await.expect("test db");
    let pool = db.pool().clone();
    let m = Moderation::new(pool.clone(), Arc::new(uid));
    let boss = account(&pool, "boss").await;
    let subject = account(&pool, "subjectstaff").await;
    let reporter = account(&pool, "reporter").await;
    staff_server(&pool, boss).await;
    m.file_report(reporter, &about(subject)).await.unwrap();
    let (case, _) = the_case(&pool).await;

    let me = staff(subject);
    let mine = Who::Staff(&me);
    assert!(m.list_cases(&mine, &all()).await.unwrap().items.is_empty());
    assert_eq!(m.inbox_count(&mine).await.unwrap().reports, 0);
    assert_eq!(m.inbox(&mine, None, 25).await.unwrap().items.len(), 0);
    let gone = Some(ModError::NotFound("case"));
    assert_eq!(m.get_case(&mine, case).await.err(), gone);
    assert_eq!(m.set_state(&mine, case, &dismiss()).await.err(), gone);
    assert_eq!(m.add_note(&mine, case, "hm").await.err(), gone);
    assert_eq!(m.refuse_own_case(&mine, case).await.err(), gone);

    let other = staff(boss);
    let theirs = Who::Staff(&other);
    assert_eq!(m.list_cases(&theirs, &all()).await.unwrap().items.len(), 1);
    assert!(m.get_case(&theirs, case).await.is_ok());
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn the_sole_staff_member_reads_the_case_without_the_reporter_and_cannot_act() {
    let db = TestDb::new().await.expect("test db");
    let pool = db.pool().clone();
    let m = Moderation::new(pool.clone(), Arc::new(uid));
    let boss = account(&pool, "soleboss").await;
    let reporter = account(&pool, "solereporter").await;
    staff_server(&pool, boss).await;
    m.file_report(reporter, &about(boss)).await.unwrap();
    let (case, _) = the_case(&pool).await;

    let me = staff(boss);
    let mine = Who::Staff(&me);
    let d = m.get_case(&mine, case).await.unwrap();
    assert!(d.about_viewer);
    assert_eq!(d.access, "read");
    assert!(
        d.reports
            .iter()
            .all(|r| r.reporter.is_none() && r.note.is_empty())
    );
    assert!(d.notes.is_empty() && d.events.is_empty());
    let json = serde_json::to_string(&d).unwrap();
    assert!(!json.contains(&reporter.to_string()));
    assert_eq!(m.list_cases(&mine, &all()).await.unwrap().items.len(), 1);
    assert_eq!(
        m.set_state(&mine, case, &dismiss()).await.err(),
        Some(ModError::Forbidden)
    );
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn a_server_owner_alone_is_reported_to_platform_staff() {
    let db = TestDb::new().await.expect("test db");
    let pool = db.pool().clone();
    let m = Moderation::new(pool.clone(), Arc::new(uid));
    let owner = account(&pool, "lonemod").await;
    let reporter = account(&pool, "lonereporter").await;
    let guild = uid();
    exec(
        &pool,
        "INSERT INTO guilds (id, name, owner_id) VALUES ($1, 'Club', $2)",
        &[guild, owner],
    )
    .await;
    for who in [owner, reporter] {
        exec(
            &pool,
            "INSERT INTO guild_members (guild_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            &[guild, who],
        )
        .await;
    }
    m.file_report(
        reporter,
        &NewReport {
            guild_id: Some(guild),
            ..about(owner)
        },
    )
    .await
    .unwrap();
    let (case, routing) = the_case(&pool).await;
    assert_eq!(Routing::parse(&routing), Some(Routing::Platform));
    let gm = Who::GuildMod {
        user_id: owner,
        guild_id: guild,
    };
    assert!(m.list_cases(&gm, &all()).await.unwrap().items.is_empty());
    assert_eq!(
        m.get_case(&gm, case).await.err(),
        Some(ModError::NotFound("case"))
    );
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn the_warning_points_at_the_help_page_not_at_an_appeal() {
    let db = TestDb::new().await.expect("test db");
    let pool = db.pool().clone();
    let dms = Arc::new(Dms::default());
    let m = Moderation::new(pool.clone(), Arc::new(uid)).with_notifier(dms.clone());
    let subject = account(&pool, "warned").await;
    let reporter = account(&pool, "warner").await;
    let boss = account(&pool, "warnstaff").await;
    m.file_report(reporter, &about(subject)).await.unwrap();
    let (case, _) = the_case(&pool).await;
    let s = staff(boss);
    assert!(m.warn(&Who::Staff(&s), case, "stop").await.unwrap());
    let sent = dms.0.lock().unwrap().join("\n");
    assert!(sent.contains("contact shown on the Help page"), "{sent}");
    assert!(!sent.contains("appeal"), "{sent}");
}

/// p116 #79 (D-1065): what the route asks for when the moderator cannot view the reported channel.
#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn a_hidden_channel_leaves_the_content_and_the_reporter_out() {
    let db = TestDb::new().await.expect("test db");
    let pool = db.pool().clone();
    let m = Moderation::new(pool.clone(), Arc::new(uid));
    let owner = account(&pool, "hidowner").await;
    let subject = account(&pool, "hidsubject").await;
    let reporter = account(&pool, "hidreporter").await;
    let guild = uid();
    exec(
        &pool,
        "INSERT INTO guilds (id, name, owner_id) VALUES ($1, 'Club', $2)",
        &[guild, owner],
    )
    .await;
    for who in [owner, subject, reporter] {
        exec(
            &pool,
            "INSERT INTO guild_members (guild_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            &[guild, who],
        )
        .await;
    }
    m.file_report(
        reporter,
        &NewReport {
            guild_id: Some(guild),
            ..about(subject)
        },
    )
    .await
    .unwrap();
    let (case, _) = the_case(&pool).await;
    let gm = Who::GuildMod {
        user_id: owner,
        guild_id: guild,
    };
    let seen = m.get_case_view(&gm, case, false).await.unwrap();
    assert!(!seen.channel_hidden && !seen.evidence.is_empty());
    let hidden = m.get_case_view(&gm, case, true).await.unwrap();
    assert!(hidden.channel_hidden);
    assert!(hidden.evidence.is_empty() && hidden.notes.is_empty());
    assert!(
        hidden
            .reports
            .iter()
            .all(|r| r.reporter.is_none() && r.note.is_empty())
    );
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn staff_do_not_see_or_work_a_subtree_case_they_are_in() {
    let db = TestDb::new().await.expect("test db");
    let pool = db.pool().clone();
    let m = Moderation::new(pool.clone(), Arc::new(uid));
    let boss = account(&pool, "treeboss").await;
    let inviter = account(&pool, "treeinviter").await;
    let banned = account(&pool, "treeroot").await;
    staff_server(&pool, boss).await;
    let (case, request) = (uid(), uid());
    exec(
        &pool,
        "INSERT INTO moderation_subtree_cases (id, root_account_id, category, opened_by) \
         VALUES ($1, $2, 'spam', $3)",
        &[case, banned, boss],
    )
    .await;
    for (node, sql) in [
        (
            banned,
            "INSERT INTO moderation_subtree_nodes (case_id, account_id, role, depth, registered_at, unactivated, \
             status) VALUES ($1, $2, 'root', 0, now(), FALSE, 'not_active')",
        ),
        (
            inviter,
            "INSERT INTO moderation_subtree_nodes (case_id, account_id, role, depth, registered_at, unactivated, \
             status) VALUES ($1, $2, 'inviter', -1, now(), FALSE, 'review')",
        ),
    ] {
        exec(&pool, sql, &[case, node]).await;
    }
    exec(
        &pool,
        "INSERT INTO moderation_requests (id, kind, case_id, target_account_id, reason, proposed_by) \
         VALUES ($1, 'sterilize', $2, $3, 'evidence', $4)",
        &[request, case, inviter, boss],
    )
    .await;

    let me = staff(inviter);
    let mine = Who::Staff(&me);
    let gone = Some(ModError::NotFound("case"));
    assert!(m.list_subtree_cases(&mine, false).await.unwrap().is_empty());
    assert!(m.list_requests(&mine).await.unwrap().is_empty());
    assert_eq!(m.subtree_case(&mine, case).await.err(), gone);
    assert_eq!(
        m.clear_node(&mine, case, inviter, Some("me")).await.err(),
        gone
    );
    assert_eq!(
        m.close_subtree_case(&mine, case, Some("done")).await.err(),
        gone
    );
    assert_eq!(m.approve_request(&mine, request).await.err(), gone);
    assert_eq!(
        m.reject_request(&mine, request, Some("no")).await.err(),
        gone
    );

    let other = staff(boss);
    let theirs = Who::Staff(&other);
    assert_eq!(m.list_subtree_cases(&theirs, false).await.unwrap().len(), 1);
    assert_eq!(m.list_requests(&theirs).await.unwrap().len(), 1);
    assert!(m.subtree_case(&theirs, case).await.is_ok());
}

#[tokio::test]
#[ignore = "needs SR_TEST_DATABASE_URL"]
async fn a_takedown_about_the_reader_keeps_its_row_without_the_case_or_the_complainant() {
    let db = TestDb::new().await.expect("test db");
    let pool = db.pool().clone();
    let m = Moderation::new(pool.clone(), Arc::new(uid));
    let boss = account(&pool, "tkboss").await;
    let subject = account(&pool, "tksubject").await;
    let clerk = |id: i64| Caller {
        permissions: P::MANAGE_TAKEDOWNS | P::STAFF_BASIC,
        ..staff(id)
    };
    let other = clerk(boss);
    let theirs = Who::Staff(&other);
    let d = m
        .create_notice(
            &theirs,
            &NewNotice {
                kind: TakedownKind::Copyright,
                notifier_name: "Ada Complainant".into(),
                notifier_contact: "ada@example.test".into(),
                legal_basis: "A song".into(),
                locations: vec![],
                original_text: "Signed, Ada Complainant".into(),
                received_at_ms: None,
            },
        )
        .await
        .unwrap();
    let notice = d.summary.id;
    exec(
        &pool,
        "UPDATE moderation_cases SET subject_account_id = $2 WHERE id = $1",
        &[d.summary.case_id.unwrap(), subject],
    )
    .await;

    let me = clerk(subject);
    let mine = Who::Staff(&me);
    let list = m.list_notices(&mine, None, 50).await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].case_id, None);
    assert!(list[0].notifier_name.is_empty());
    let one = m.get_notice(&mine, notice).await.unwrap();
    let export = m.export_register(&mine).await.unwrap();
    for detail in [&one, &export[0]] {
        let json = serde_json::to_string(detail).unwrap();
        assert!(!json.contains("Complainant") && !json.contains("ada@example.test"));
        assert!(!json.contains("case_id\":\""));
    }

    let full = m.get_notice(&theirs, notice).await.unwrap();
    assert_eq!(full.summary.notifier_name, "Ada Complainant");
    assert!(full.summary.case_id.is_some());
}
