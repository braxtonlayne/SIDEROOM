# Moderation and compliance (Phase 7 specification)

Status: **steps 1 and 2 of section 13 are built (P18, M-25 (a) and (b)): reports, cases, holds, appeals and the Admin > Moderation queue and case pages (sections 3, 4, 9 items 1, 3 and 4), and the takedown register with the strike counter, counter-notices and the library and cinema integration (section 5, notes in section 16). Step 5 (section 10, the suspicion panel, the automatic case and the evasion signals) is built in P19, see section 17. Sections 6 and 7 (the data-request queue, the age tools) and the dashboards of section 9 are built in P18 and P19 (section 13, section 17). Graduated moderation, profile vouches, the takedown and delisting of storage mounts and shelves, and the later erasure rules are built in waves 44 to 53, see section 18.** The item list is `docs/inventory/19-moderation.md`; the code is the crate `sr-moderation`, the routes under `/moderation` and the migrations `1090_moderation_cases.sql` and `1120_takedown_register.sql`. The hooks listed in section 2 exist (XC-MOD-001, XC-MOD-002). Binding decisions: D-122 (held messages are never purged from staff view), D-125 (staff access logging), D-126 (moderation and compliance tooling is a later phase), D-023/D-030/D-031 (Person record, invite graph, suspicion), D-032 and D-184 (age gate). Where this document disagrees with `docs/01-decisions-log.md`, the log wins. Related: `docs/07-permissions-and-staff.md`, `docs/09-retention-and-privacy.md`, `docs/12-deployment-and-operations.md` section 9, `docs/15-threat-model.md`, `docs/specs/admin-staff-server.md`.

Naming: `guild` in code, API and database; "server" in UI copy and docs.

This spec describes tooling. It does not set policy. The operator decides what is allowed and what the legal duties of their jurisdiction are (`docs/12` section 9 is a reminder, not legal advice).

## 1. Goals and non-goals

Goals:
1. Let members tell staff about content or people that break the rules, with enough context for staff to act and without exposing the reporter.
2. Give staff one place to track a problem from first report to outcome (the **case**), with an audit trail.
3. Let the operator process a takedown (copyright or illegal content) quickly and prove what was done and when.
4. Let a person exercise data-subject rights (access, export, correction, erasure) in a way that respects holds and the permanent Person record (D-124, D-030).
5. Enforce the age and NSFW policy that already exists in product (D-032, D-184) with staff-side tooling.
6. Surface inviter suspicion (D-031) and ban-evasion signals to the right staff.

Non-goals: automated content classification, third-party moderation services (the platform never phones home, AGENTS rule 5), inspection of end-to-end encrypted voice or video (nothing is recorded, doc 09), legal advice.

## 2. What exists now (reserved hooks)

| Hook | Where | Notes |
|---|---|---|
| `moderation_holds` table | migration 0011 | `id`, `reason`, `created_by`, `case_ref` (free text until cases exist), `created_at` |
| `messages.hold_id` | migration 0012 | A held message gets no `purge_after` (D-122). Users can still delete it from user view |
| `attachments.hold_id`, `submissions.hold_id` | migration 0580 | The same hold can freeze an attachment or a library/cinema submission |
| `person_bans.category` (`serious` / `standard`) | migration 0131 | Severity. `serious` propagates suspicion to the inviter (D-031) |
| `person_bans.reason_category` | migration 0580 | Why a ban was made, from a fixed vocabulary (section 8). Nullable for older bans |
| Retention guards | `sr-server` jobs, `sr-db` chat repo | The message purge skips held messages and messages with a held attachment. The abandoned-upload sweep skips held attachments |
| `moderation.reports` flag | `sr-features`, default **off** | Report entries in message, user, channel, server, library and cinema surfaces render only when on. Since step 1 (P18) choosing Report opens the report dialog, which sends `POST /moderation/reports`; the route answers 403 `SrFeatureDisabled` while the flag is off |
| `moderation_holds.case_id`, `scope_kind`, `scope_id`, `released_at`, `released_by`, `release_reason`, `reviewed_at` | migration 1090 | The hold implementation (section 4.3). `case_ref` stays for older free text |
| `moderation.reports_per_day`, `moderation.hold_review_days`, `moderation.case_reopen_days`, `moderation.shared_ip_max_persons`, `moderation.new_account_after_ban_days` | platform settings (Admin > Limits) | Reports per account per day (20), days before a hold is flagged for review (90), days a closed case can be reopened (30), most people on one sign-in address before it counts as a shared network (4, bounds 2 to 50, D-346), days after a ban within which a new account counts as "soon after" (14, bounds 1 to 90, D-346) |
| `takedown_notices`, `takedown_items`, `takedown_events`, `takedown_strike_reviews`, `blocked_objects`; `hold_id` on `reading_series`, `reading_chapters`, `video_titles`, `video_episodes` | migration 1120 | The takedown register (section 5, notes in section 16). A held catalogue row cannot be deleted (trigger); `moderation_holds.scope_kind` gains `library_series`, `library_chapter`, `cinema_title`, `cinema_episode` |
| `moderation.audit_retention_days` | platform setting | Guild audit log retention, default 45 days (D-158) |

Built in step 1: `sr-moderation::holds` is the one implementation. `place_hold_in` and `release_hold_in` take a transaction and say who acted (`None` is the system, as when a report freezes the reported message), for the takedown register and the data-request queue to call; `Moderation::place_hold` and `release_hold` add the platform-staff check (`MANAGE_CASES`, D-213) and the access-log row. The review housekeeping (draft abandonment and the purge of rejected submissions) now skips held submissions too.

Rule for every future retention job (large-attachment expiry, rejected-submission file purge, any new sweep): **a row with a non-null `hold_id` is never deleted or expired, and its stored object is never removed.** A job that touches a table with `hold_id` must carry that predicate and a test that proves it. `login_events` has no `hold_id` by decision (D-347): its 180-day deletion has no hold exception, and what staff need to keep is the finding, snapshotted when a signal is confirmed (section 17).

## 3. Reports

### 3.1 Who and what can be reported

| Target | Entry point | Target id |
|---|---|---|
| Message (guild, DM, group DM, thread) | message menu | message id (+ channel id) |
| User | member list, profile, DM row, friends page | account id |
| Guild channel | channel context menu | channel id |
| Server | server menu | guild id |
| Library item | series page | series id |
| Cinema item | title page | title id |
| Other (invite, expression, app, theme) | later | typed id |

Reports are filed by any logged-in account that can see the target. A report on a DM message is allowed for a participant of that DM only.

### 3.2 Report form

Category (the section 8 vocabulary plus "something else"), a free-text note (up to 2000 characters), and an optional "also block this person". The client sends only ids and the note. **The server snapshots the evidence**: for a message, its content, attachments index, embeds and the ten messages before and after it, taken at report time, so deleting the message later does not erase the evidence. Filing a report places a **hold** (section 4.3) on the reported message and its attachments; user and channel targets have nothing to freeze. The report hold freezes the evidence (the row and its attachments survive the author's deletion and every purge); it hides nothing from anyone, and the case's dismissal releases it (D-328).

### 3.3 Reporter privacy

- The reported person never sees who reported them. Server moderators do not see the reporter unless the reporter ticks "moderators may see my name" in the report form (off by default); platform staff always see it (D-209).
- Nobody can open or act on a case about their own account or Person: it is missing from their lists and counts. The only staff member sees the category and reported content, but not the reporter or their note, and cannot act (D-1063).
- Server moderators see reported content only if they can view the channel and read its history; otherwise they can escalate (D-1065).
- A report alone does not hide a status ring; platform staff can remove it from the case (D-1095).
- Reporter identity, when platform staff open it, is access-logged like private content (D-125).
- Rate limit: reports per account per day (a platform setting), and one open report per (reporter, target).
- Reporting never auto-actions. Nothing is hidden or removed from the reported person until a human acts.
- Reporters get a status they can read (received, under review, closed) and a short outcome line, never the other party's details.

### 3.4 Routing

| Target lives in | Goes to |
|---|---|
| A guild | The guild's moderators (`MANAGE_MESSAGES` or a configured report channel) and only them, with an escalate button to platform staff. Platform staff see it once it is escalated (D-209) |
| A DM or group DM | Platform staff only (no guild moderator may read DMs) |
| Library or cinema item | Reviewers (`REVIEW_READING` / `REVIEW_MEDIA`) and `DELETE_CONTENT` holders |
| A user outside any guild context, a server itself, anything flagged illegal content or child safety | Platform staff (`PLATFORM_BAN`, `MANAGE_ACCOUNTS`) |

Reports in the child-safety and illegal-content categories (`child_safety`, `illegal_content`) are always escalated to platform staff regardless of where they were filed (D-209).

**Reported DMs (D-214).** A platform reviewer may read a reported DM message within the snapshot only: the reported message and the ten before and after it, taken at report time by the reporter's own action (a participant exposing a conversation they are part of). Opening the snapshot is access-logged with the case id as the reason. Reading anything beyond the snapshot needs `READ_PRIVATE_CONTENT` and the normal D-125 flow.

## 4. Cases

A **case** groups everything about one problem: one or more reports, evidence, holds, notes and actions. It is the unit staff work, and what `moderation_holds.case_ref` points at.

### 4.1 Data

`cases`: id, state, category, severity, subject (Person id and the account(s) involved), guild id (null for platform), assignee, opened_by (report or staff), opened_at, closed_at, outcome. `case_reports`, `case_evidence` (snapshots, immutable), `case_notes` (internal, append-only), `case_events` (timeline). In the Phase 7 migration `moderation_holds.case_ref` becomes a foreign key to `cases.id`; existing free-text refs are migrated or left null.

### 4.2 Lifecycle

`open` -> `triage` -> `investigating` -> `actioned` or `dismissed` -> `closed`. Reopening is allowed within a configurable window, then a new case links to the old one. Duplicate reports on the same target attach to the open case.

### 4.3 Holds

- The report hold of section 3.2 is the system's, not a staff action, and is released by dismissal; reopening a dismissed case places it again on a reported message that still exists (D-328).
- Placing a hold needs a reason and a case, and is a platform-staff action (`MANAGE_CASES`, D-213): server moderators delete, time out, kick and ban inside their server, but a hold overrides the author's deletion rights (D-122) and is therefore not theirs to invoke. Releasing a hold needs a reason. Both are logged.
- Holds never expire by themselves and nothing silently unfreezes. A hold older than `moderation.hold_review_days` (default 90) is flagged for review on the holds dashboard (D-212).
- Holds stack: each covered row is recorded per hold, and releasing one keeps what another active hold covers. Ending a takedown keeps an item down and held while another notice covers it. A deleted channel keeps held messages until release (D-1059).
- Hold scope: a message (and its attachments and edit history), an attachment, a submission, or all of a user's messages in a window.
- A held message stays visible to high-level staff (`READ_PRIVATE_CONTENT`) indefinitely, even after the author deletes it (D-122); the author's user view still hides it.
- Releasing a hold on a row whose `purge_after` is long past makes it purgeable on the next job run; the job logs the count.
- Reading held private content is access-logged with a reason (D-125).

### 4.4 Actions

From a case, staff with the right bit can: delete or restore content, remove an attachment, warn, time out, kick, guild-ban, platform-ban (with `category` and `reason_category`), suspend an account, take down a library or cinema item, and place or release a hold. Every action writes a `case_events` row and the existing audit log. The split (D-331): a platform staff member's action is a row in the platform access log in the same transaction; a server moderator's outcome (escalate, dismiss, actioned, an action recorded) is a row in that server's audit log (`moderation_case_escalated`, `moderation_case_dismissed`, `moderation_case_actioned`, `moderation_case_action_recorded`) carrying the case id, category and outcome line, never the reporter and never note text; claiming and notes write nothing. The actions that act on the world (delete or restore a message, remove one attachment, time out, kick, ban from the server, suspend an account) run through the chat and account services as the acting person and write the audit row those tools write, tagged `case:<id>`. Server moderators can use only guild actions; platform actions need platform bits (doc 07 section 3).

### 4.5 Notifications to the subject

When an action is taken against a person, they receive a system DM stating what was done, the rule category, the duration, and how to appeal. It never names the reporter. Serious-category bans may skip the DM when staff judge it unsafe.

### 4.6 Appeals

Appeals are wanted at launch, kept minimal (D-215). Banned or suspended accounts cannot log in (D-124 keeps the account). The ban screen offers an appeal form that creates an appeal linked to the case: one appeal per decision, reviewed by a different staff member than the one who decided; when nobody else holds the bit, the Owner reviews it; there is no second appeal.

## 5. Takedown workflow

Two kinds: **copyright** notices and **illegal-content** notices (anything the operator's jurisdiction requires removing). Notices arrive at the contact address the operator publishes (`docs/12` section 9). Staff enter a notice in Admin -> Moderation -> Takedowns; there is no public form in v1.

1. **Intake.** Record notifier name and contact, claimed work or legal basis, exact URLs or ids, date received, the original text (attached), and who entered it. A case opens with `category = illegal_content` or a copyright category.
2. **Triage (target: within one business day).** Identify the content in SIDE ROOM (message, attachment, library series or chapters, cinema title or episode, media file). Reject incomplete notices with a templated reply.
3. **Hold, then disable.** Place a hold on the affected rows (so evidence and the stored object survive) and make the content unavailable: unpublish a library or cinema item, set a message to `staff_removed`, block the stored object on the media/CDN path. Held and removed are different: removed content stays out of every user view; held content stays in the evidence store.
4. **Notify the uploader or author.** System DM with the notice summary (not the notifier's personal data unless required), and the counter-notice path where the operator's policy has one.
5. **Counter-notice and restore.** Staff can record a counter-notice, set a restore-after date if the operator's policy uses one, and restore content. Restore is a logged action.
6. **Repeat-infringer tracking.** Each upheld takedown against an account is a strike event on the Person. Default (MOD-4, owner's call, see section 14): staff-entered notices only, counter-notices recorded by staff, and `moderation.strike_review_threshold` = 3 upheld takedowns in 12 months opens a review case, never an automatic suspension. The threshold is operator-configurable.
7. **Closure and retention.** Closed cases, evidence snapshots and takedown notices are kept forever, consistent with the permanent Person record (D-124, D-212). The takedown register is exportable (CSV/JSON). The register and the data-request queue need `MANAGE_TAKEDOWNS` (D-210).

The platform never judges whether a notice is valid in law. It records, holds, removes on staff action, and keeps the trail.

## 6. Data-subject requests

Extends the self-service export (`docs/09` section 4) and the deletion request stub (`account_delete_requests`, migration 0131).

| Right | Handling |
|---|---|
| Access / portability | The user's own "Request my data" export (JSON + attachments index, 7-day link). Staff can trigger it on a person's behalf after identity verification, logged |
| Rectification | Self-service profile and settings. Staff can correct Person-link errors with a logged reason |
| Erasure | The user starts deletion (D-029); the account becomes "Deleted User" and messages stay unless the member deleted them (D-029, D-318); the member can bulk-delete them, with their reactions and poll votes, first from Settings, Privacy (D-324, D-332), and staff can queue the same run on the erasure request (N-06); deleted messages follow the 30-day purge (D-121). The Person record, invite graph, invoices and staff-side moderation history are **retained** (D-124, doc 09). The user is told this up front. Held rows are retained while held |
| Restriction / objection | Staff tool to hide an account's activity from discovery while a request is reviewed; no data is deleted; the member is told by system DM when it starts and ends (D-343) |
| Request log (built, M-25 step c; the log holds the extension row and a notice row next to it (D-327); the extension notice is sent as a system DM when the member can be reached, `member_notified_at` records it, an extension granted after the original due date is marked "extended late", otherwise staff answer on the intake channel, D-317; the erasure outcome names eight retained records, including the messages and uploads the member did not delete, D-318, and `delete_account` blanks session and sign-in addresses, N-03: `/admin/data-requests`, `MANAGE_TAKEDOWNS`; states `open`, `verified`, `running`, `completed`, `declined`; the export run queues the self-service `user.data_export` job without its 24-hour cooldown, the erasure run calls account deletion and writes the retained records into the outcome, and is run by a staff member other than the one who verified the request (the Owner when nobody else holds `MANAGE_TAKEDOWNS`, D-562); rows are never deleted) | Each request is a `data_requests` row (kind, requester, verified by, state, due date, outcome). The Admin queue shows due dates against the operator's configured deadline: `compliance.data_request_deadline_days`, default 30 (MOD-6 default, the owner names the jurisdiction) |

When a deletion request meets a hold, the held rows are kept, the request outcome says why, and the hold's case is flagged for a decision (release, or retain with a stated legal basis). Staff, not the system, decide.

## 7. NSFW and age policy enforcement

Product behaviour already decided: a one-time 18+ confirmation stored on the account (D-032); age-restricted library titles are visible to everyone but opening one needs confirmation (D-184); age-restricted channels are marked `nsfw`.

Staff tooling to add:
- **Mark and unmark** content as age-restricted (series, titles, channels) from a case or the item page, logged; the change applies on the next request.
- **Misplaced NSFW**: a report category "adult content outside an age-restricted place". Actions: move or delete the message, mark the channel `nsfw`, warn the author.
- **Underage handling.** For an account found to be under 18 (self-declared or reported), staff can reset the age confirmation, which re-prompts. Default (MOD-5, owner's call, see section 14): a minimum registration age of 13 (`accounts.minimum_age`, self-declared, stated on the invite landing); an account found to be under 18 is reset-and-restricted, not banned; one found under 13 is suspended with `reason_category = other` and a note and an erasure request is opened for staff to run or decline (D-341), and the inviter is told only that the invitee did not meet the entry rules. Child-safety reports always escalate (section 3.4) and carry the `child_safety` reason category.
- **Previews**: unfurls and embeds from age-restricted channels are not shown in places that do not require the age gate.
- **Dashboard metrics**: counts of age-restricted items, recent age-gate resets, open child-safety cases.

## 8. Ban reason taxonomy

`person_bans.category` stays the severity flag that drives suspicion. `reason_category` (enum `ban_reason_category`, migration 0580) is the why, picked in the ban dialog and used by reports and dashboards:

| Value | Meaning | Typical severity |
|---|---|---|
| `spam` | Unsolicited bulk content, scams | standard |
| `harassment` | Harassment, hate, threats | standard (staff can raise it) |
| `illegal_content` | Content unlawful to host | serious |
| `child_safety` | Sexual content involving minors, grooming | serious |
| `ban_evasion` | Returning after a ban | standard (staff can raise it) |
| `fraud` | Payment fraud, chargeback abuse, impersonation | serious |
| `platform_abuse` | Attacks on the service, scraping, exploit abuse | serious |
| `nsfw_policy` | Adult content outside allowed places | standard |
| `other` | A note is required | standard |

Serious by default (D-211): `illegal_content`, `child_safety`, `fraud`, `platform_abuse`. `harassment` and `ban_evasion` default to standard and the ban dialog lets staff raise them; `spam`, `nsfw_policy` and `other` default to standard. These are presets only. The severity staff choose is stored in `category`, which is what the invite graph reads, so changing the default mapping later never rewrites history. Adding a value is a forward-only migration.

## 9. Staff dashboards (Admin -> Moderation)

All views sit behind existing staff permissions; every read of private content follows D-125.

1. **Queue**: open cases by age, category, severity, assignee; filter by guild; claim and release.
2. **Reports inbox**: reports not yet picked up (state `received`, case `open`, no assignee), grouped by case, bulk dismiss with a reason (D-339).
3. **Case detail**: timeline, evidence snapshots, linked accounts and Person, holds with release, notes, actions, appeal.
4. **Holds list**: every active hold with its case, age and size of held content; a warning for holds older than a configurable limit so they are reviewed, not forgotten.
5. **Takedown register**: notices, states, due dates, strikes.
6. **Data requests**: queue with deadlines.
7. **Bans**: platform bans by `reason_category`, severity and age; lift with reason, with the figures of item 8's ban section above the list (D-340).
8. **Health**: reports per day, median time to first action, reopen rate, appeal outcomes. Aggregates only; no per-staff ranking by default.
9. **Retention check**: counts of rows skipped by purge jobs because of holds, so the operator sees what is accumulating.

## 10. Inviter-suspicion tooling

Builds on D-031 and doc 06 section 5.4, which already define the rule (a serious-cause ban of an invitee raises the inviter Person's `suspicion_level`; configurable freeze and escalation thresholds; staff can clear). Phase 7 adds:

- A **suspicion panel** on the Person page: the history (`suspicion_events`), banned descendants with their `reason_category`, and the invite path to the root.
- An **auto-opened case** when a threshold is crossed (invites frozen, escalation), assigned to senior staff and linked to the banning case.
- **Evasion signals** shown to staff, never auto-acted on: shared login IPs inside the 180-day window (doc 09), a matching Discord identity, shared invite lineage, a new account created shortly after a ban. A signal creates a review item, not a ban.
- A **clear with reason** action, logged and visible on the Person page; clearing does not delete events.
- The inviter is told only that invite creation is paused for review, never which invitee caused it.

## 11. Permissions

Two platform bits are added (D-210, doc 07 section 3): `MANAGE_CASES` (bit 22: open, assign, act on and close cases; place and release holds) and `MANAGE_TAKEDOWNS` (bit 23: the takedown register and the data-request queue). Moderator gains `MANAGE_CASES`; Senior Staff gains both. Reports otherwise use existing guild bits and the platform bits `PLATFORM_BAN`, `MANAGE_ACCOUNTS`, `MANAGE_INVITES`, `DELETE_CONTENT`, `READ_PRIVATE_CONTENT` and `VIEW_ACCESS_LOG`.

## 12. Threat model additions (feed `docs/15`)

- Report abuse (mass false reports to silence someone): rate limits, dismissed-report counters per reporter, no automatic action.
- Retaliation against reporters: reporter identity hidden and access-logged.
- Evidence tampering: snapshots are immutable; holds prevent purge; case events are append-only.
- Staff abuse of access: reason + 2FA re-prompt + hash-chained access log (D-125).
- Hold leakage: held content is visible only to `READ_PRIVATE_CONTENT` holders.

## 13. Delivery plan

1. **Built (P18).** Cases, reports (guild-scoped), hold UI and release, appeals; turn `moderation.reports` on (a platform-wide flag, D-329; there is no per-server pilot switch). The web client reads the flag from `GET /sr/features/flags` (D-216), so it can be turned on per environment without a rebuild.
2. **Built (P18).** Takedown register and library/cinema integration (section 16).
3. **Built (P18).** Data-request queue (section 6; deadlines, extension, export and erasure runs). P19 added the hold decision after an erasure, the restriction and the rectification tools (section 17.3).
4. **Built (P19).** Dashboards and metrics (section 17.1).
5. **Built (P19).** Suspicion panel and evasion signals (section 17.2).

Each step ships behind its own flag and adds the retention-guard test for any purge it touches.

## 14. Owner questions: answered, and still open

Answered 2026-10-15 (docs/open-question-answers.md, MOD-1 to MOD-11). Adopted, folded into the sections above:

1. MOD-1, D-209: report routing and reporter visibility (sections 3.3 and 3.4).
2. MOD-2, D-210: the `MANAGE_CASES` and `MANAGE_TAKEDOWNS` bits (section 11, doc 07 section 3).
3. MOD-3, D-211: serious-by-default ban reasons (section 8).
7. MOD-7, D-212: closed cases and evidence are kept forever; holds are flagged for review after `moderation.hold_review_days` (sections 4.3 and 5).
8. MOD-8, D-213: holds are placed by platform staff only (section 4.3).
9. MOD-9, D-214: reported DM messages are readable within the snapshot (section 3.4).
10. MOD-10, D-215: minimal appeals at launch (section 4.6).
11. MOD-11, D-216: `GET /sr/features/flags` for `client_visible` platform flags, replacing the build-time `VITE_FEATURE_MODERATION_REPORTS` seed (section 13).

Still open, `NEEDS-OWNER` (legal), with the default that applies until the owner decides:

4. MOD-4, D-293, copyright: **built (P18, step 2; the answer is still a project default, not legal advice).** Staff-entered notices only; counter-notices recorded by staff; a review case at 3 upheld takedowns in 12 months (`moderation.strike_review_threshold`, `moderation.strike_window_months`, Admin > Features), never an automatic suspension; the content returns 10 business days after a counter-notice unless staff noted a court filing (section 5, notes in section 16). A lawyer should check the points named in D-293.
5. MOD-5, D-294 (p17: the setting `accounts.minimum_age` is real, registration records the affirmed age in `accounts.age_declared` and states it on the landing and the form), underage accounts: minimum age 13 by self-declaration (`accounts.minimum_age`); under 18 is reset-and-restrict; under 13 is a suspension (section 7). Since D-311 (M-21) the age confirmation is its own unticked checkbox on the registration form, separate from the house notes. Not legal advice: a lawyer should check the digital-consent age where the instance runs, whether self-declaration is enough there, that reset-and-restrict is the right handling for 13 to 17, and that a separate unchecked box is an acceptable form of the declaration. D-341 adds: whether actual knowledge of an under-13 obliges deletion rather than suspension where the instance runs, how long the operator may wait for a parent, and whether the parent's identity must be verified before the account is kept.
6. MOD-6, D-295 (p17: `compliance.data_request_deadline_days`, `operator_country` and `operator_contact` are real settings; the privacy summary and `/help` show the operator details; the data-request queue is built, M-25 step c: `data_requests` computes `due_at` from the deadline when a request is entered, one extension of at most 60 days (days, not calendar months, D-316) is recorded with a reason and the member is told by system DM when reachable (D-317), and the Admin page shows the due date with overdue marking), data-subject deadlines and jurisdiction: the queue shows a due date from `compliance.data_request_deadline_days` (default 30); the deletion screen and the data-export README say that the Person record, invite graph, invoices and staff-side moderation history are kept (D-124) and why (G-66). Whether that retention is lawful where the instance runs is the owner's call (section 6). Lawyer list additions (D-316 to D-318): that counting the two months of article 12(3) as 60 days is acceptable; the basis for keeping messages and uploads the member did not delete; whether the linked Discord id should be stored as a keyed hash rather than in the clear; the invoice retention period (`compliance.invoice_retention_years`, default 10, counted from the end of the year of payment, detached afterwards, D-325) and its start; the basis for each hold. D-343 adds: whether, for an invite-only service of this kind, a restriction may be limited to the discovery processing while the member stays visible in their own servers, and whether the DM meets article 18(3) when the member cannot be reached.

## 15. Implementation notes, step 1 (P18)

How step 1 reads the sections above, where the code chose a detail the text left open:

- **Tables** (migration 1090): `moderation_cases`, `moderation_reports`, `moderation_case_evidence`, `moderation_case_notes`, `moderation_case_events` (the timeline; actions are events), `moderation_appeals`, plus columns on `moderation_holds`. Evidence, notes and events refuse UPDATE and DELETE (trigger), so "kept forever" holds in the database, not by convention. No foreign key points at guilds or channels, so a case outlives a deleted server.
- **Two hats.** A server's moderator (`MANAGE_MESSAGES` in the case's server) and platform staff (`MANAGE_CASES`) use the same `/moderation/cases/{id}` routes; `rules::pick_who` picks the hat from the case's routing, and `rules::access` says what it may do (read, work, manage). Platform staff do not see a guild-routed case until its moderators escalate (D-209); after escalating, the moderators keep a list row and lose the detail. Holds, warnings, bans and appeals need `manage`, which only `MANAGE_CASES` gives.
- **Reporter privacy.** Case events never carry the reporter's id, so the timeline is safe for moderators to read. The reporter is returned to platform staff always (the read is an access-log row, `moderation.reporter.read`) and to server moderators only when the report ticked "moderators may see my name".
- **Always-escalated categories.** A `child_safety` or `illegal_content` report is routed to platform staff at once. When one attaches to a case a server is already working, the case flips to platform routing silently (`escalated_by` stays empty so the server's list does not show it).
- **System holds.** Reporting a message freezes it and its attachments with a hold whose `created_by` is empty. D-213 (holds are staff's) is about the manual tool; the report hold is the automatic evidence freeze of section 3.2 (D-328). It hides nothing. Dismissing the case releases the system holds of that case (staff holds stay) and moving a dismissed case back to work places the hold again; a message deleted while held gets its `purge_after` on release.
- **Releasing a hold on a message deleted while held** gives it a `purge_after` (deletion time plus `retention.deleted_message_days`), because deleting a held message clears it (D-122). It is purgeable at the next purge run.
- **Appeals** hang off a platform ban (`person_bans.id`, unique), so there is one per decision and no second one. A banned account has no session: `POST /moderation/appeals` is public and proves the account with its credentials under the sign-in throttles. The appeal joins the case that made the ban (a `platform_ban` case event names the ban id) or opens one.
- **Restore a message from a case (P18, N-21).** A message in `user_deleted` or `staff_removed` that still exists comes back through `ChatService::restore_message`, as the acting person: `MANAGE_MESSAGES` in its channel is re-checked, a message that is not deleted answers 409, and so does one already due for purge (the purge job removes its stored files first, so a restore racing it would leave a message without its attachments; D-121 says a purged message is gone). A hold on the message stays (D-122); `purge_after` and `deleted_at` are cleared, a thread counts the message again. A `staff_removed` message (a platform removal) is restored only by a caller with a platform permission; a server moderator is refused. Gateway: a new domain event `MessageRestored` dispatches `MESSAGE_CREATE` with the full object, because clients dropped the message on `MESSAGE_DELETE` and ignore a `MESSAGE_UPDATE` for one they do not hold; it is a separate event so pushes, automation and bots that react to new messages do not fire, and search re-indexes it. Guild audit row: action 214 with the reason `case:<id>`. A `staff_removed` message returns only through platform staff, and one a takedown holds only through the register (D-337): the case restore answers 409 naming the notice (`TK-n`). The `MESSAGE_CREATE` of a restored message carries `restored: true`, so clients insert it without a mention badge, an unread move or an alert (D-338).
- **Remove one attachment from a case (P18, N-21).** The request names the attachment (`attachment_id`, one of the reported message's; the page offers the ones its evidence snapshot shows). The attachment leaves the message at once (`message_id` is cleared). Not held: the stored object and the row are deleted and the message goes out as `MESSAGE_UPDATE` (if it is visible). Held (its own hold, or its message's, which it then joins): object and row stay for the evidence (D-122), marked by `removed_at`, `removed_by`, `removed_case_id`, `removed_from_message_id` (migration 1130); once the hold is released, `messages.purge_deleted` deletes the object and the row (`purge_removed_attachments`). Guild audit row: action 215, reason `case:<id>`, the changes name the message, the attachment and whether it was held.
- **The timeout row carries the case.** `GuildBackend::edit_member_with_reason` (default: the plain edit) lets the member-update audit row take `case:<id>` like the kick row does.
- **Not built:** a configured report channel, and the reviewers' own queue UI beyond the queue list. Done since step 1 (N-20 to N-27): the dismissal release of the report hold, the staff form for a case without a report, the reviewers' view of Admin > Moderation, the reporter's status list in Settings > Privacy, the case-aware ban dialog on Accounts, guild audit rows for a server moderator's outcomes, and the actions through the services.

## 16. Implementation notes, step 2 (P18)

How step 2 reads section 5, where the code chose a detail the text left open:

- **Tables** (migration 1120): `takedown_notices` (the fields of step 1 of section 5, plus `triage_due_at`, `case_id`, the removal, counter-notice, court-filing and restore moments), `takedown_items` (one per piece of content, with what it looked like before, so a restore puts back exactly that), `takedown_events` (the notice timeline), `takedown_strike_reviews`, `blocked_objects`. Notices, items that were ever held and events are undeletable by trigger (D-212, kept forever).
- **States.** `received` -> `triage` (first content named) -> `removed` (upheld) or `rejected`; `removed` -> `counter_noticed` -> `restored`; a notice can also be `withdrawn` (before a decision or after) and restored by hand. Held and removed are two item states (`held`, `disabled`): `hold_notice` freezes for evidence without removing; `uphold_notice` holds what is not yet held and removes everything in one transaction.
- **Case category.** The notice opens a platform case with category `illegal_content` (severity serious) for both kinds, because the case vocabulary is the ban-reason one and has no copyright value; the notice `kind` says which. Both kinds are therefore always platform-routed (D-209). The case list and page show a badge "Copyright notice TK-n" or "Illegal-content notice TK-n" that opens the notice, and the list can be filtered by the takedown source; the `ban_reason_category` enum is unchanged (D-334).
- **Hold scopes.** `place_hold_in` freezes four more things: a library series (and its chapters), a library chapter, a cinema title (and its episodes), a cinema episode. The pages of a held chapter cannot be replaced either (trigger on `reading_pages`).
- **Disable.** Library and cinema items are unpublished (`published = FALSE`; the counters are recomputed as the catalogue code does) and put back only if they were published before. A message becomes `staff_removed` with no `purge_after` and goes back to `visible` on restore (the thread count follows). Each message removed from view is announced once after the commit through a `RemovalSink` (a `MESSAGE_DELETE` on the event bus); a restore sends nothing, the fetch path shows the message again (D-335).
- **Media path.** An upheld notice writes `blocked_objects` (single keys, `library/{series}/` style prefixes, Cinema assets by id); the CDN route reads them through a cached copy (`MediaBlocklist`, 30 seconds) after the signature check and answers 451. An upheld Cinema notice also blocks `transcode/{job}/` for every job of its assets, `originals/{asset}/` and `subtitles/{asset}/` (the staff-uploaded subtitle files, D-695; their URLs are `/cdn/hls/{asset}/u/...`, which the asset's own block already refused, so the prefix is the second lock; for that to hold the CDN also asks the blocklist about the stored key an `/cdn/hls/{asset}/...` path maps to, not only about the path's own key and asset), so a link signed before the takedown answers 451 at the next blocklist refresh (D-335).
- **Strikes.** A strike is a notice in `removed` or `counter_noticed` state whose `removed_at` lies inside `moderation.strike_window_months` (calendar months back from now), counted per Person over the uploader or author of its items. A restored or withdrawn notice no longer counts. Reaching the threshold opens one review case (platform, category `illegal_content`, timeline event `strike_review_opened`), at most one open review per Person. A library or cinema item with no creator on record has no Person and counts for nobody. Contested strikes (notices in `counter_noticed`) are counted beside the total, listed with a "counter-notice pending" marker, and written into the opening note and the `strike_review_opened` event of the review case. A restore or withdrawal that takes the count under the threshold closes the open review as `no_action` ("count fell under the threshold", one timeline event) (D-333).
- **Business days.** `restore_after` is ten business days after the counter-notice, `triage_due_at` one business day after receipt. Weekdays follow the operator country (`compliance.operator_country`): Saturday and Sunday by default, Friday and Saturday for a short list of countries (Gulf states, Egypt, Israel and so on), Friday for Iran and Afghanistan, Friday and Sunday for Brunei. No holiday calendar (D-293).
- **Housekeeping.** Job `moderation.takedown_restore` (singleton id 1120, hourly) restores every notice whose wait is over and that has no court filing noted. Its access-log row (`moderation.takedown.auto_restore`) and the hold release are attributed to the staff member who recorded the counter-notice, marked `housekeeping`.
- **Uploader DM.** Each uploader or author gets one system DM with the notice reference, the claimed basis (cut at 300 characters) and the counter-notice path (the operator contact when set). It never carries the notifier's name or contact. A second DM tells them when the content returns.
- **Item pages.** `GET /moderation/item-status` (any signed-in person) answers `none`, `held` or `taken_down` and nothing else; the Library reader and Cinema player show a banner while an item is held and their own message once it is taken down (they would otherwise only see a missing page).
- **Not built in step 2:** the dashboard view of the register (`MOD-DASH-005`), a public form (none in v1, D-293), mailing the templated reply to the notifier (staff copy it).

## 17. Implementation notes, P19

Phase 19 built steps 4 and 5 of section 13 (17.1, 17.2) and the age and data-subject tools that steps 1 to 3 left open (17.3); 17.4 says how the purge jobs of the three meet. Each subsection says how the code read the text where the text left a detail open.

### 17.1 Step 4: dashboards and metrics

How step 4 reads section 9 and section 7 (metrics), where the code chose a detail the text left open:

- **One dashboard document.** `GET /moderation/dashboard?days=` (1 to 90, default 30) answers a document whose sections follow the caller's platform bits: `MANAGE_CASES` gets `inbox`, `health`, `retention` and `age`; `PLATFORM_BAN` gets `bans`; `MANAGE_TAKEDOWNS` gets `takedowns` and `data_requests`. A caller with none of the three is refused by name (and the denial is logged). Admin > Moderation shows a Dashboard tab to the same three bits; the page draws whatever arrives.
- **Cheap by construction (migration 1140).** Every figure is bounded: a window of at most 90 days on an indexed timestamp (`moderation_cases.opened_at`, `moderation_reports.created_at`, the `kind`+`created_at` index of the case events, `decided_at`, `removed_at`, `completed_at`), a small partial set (open unassigned cases, bans in force, holds in force, open requests and notices) or a count capped at 10 000 (the retention check, shown as "at least"). Aggregates never join to people.
- **Nobody is named.** The inbox lists cases with a count of reports and the categories; the reporter, the note and the reported person are not in any dashboard answer. Health, bans and the register are totals; there is no per-staff figure. A test searches the inbox answer for the reporters' ids and notes.
- **Only what platform staff may see counts (D-209).** Health and the inbox cover cases routed to platform staff or reviewers; a server's own cases are its moderators' business and stay out of the totals.
- **Reports inbox (spec 9.2).** "Unattached" means (D-339): reports in state `received` whose case is still `open` with nobody assigned (the report model has no report without a case). A case is one target, so several reports in one group are the duplicates; `GET /moderation/dashboard/inbox` lists groups oldest first (cursor on the case id). `POST /moderation/dashboard/inbox/dismiss` takes up to 100 case ids and one reason (required) and runs each through the normal state change to `dismissed`, so every case gets its timeline event, the report-hold release (D-328) and its access-log row. A case that has left the inbox in the meantime, or that the state machine refuses, is listed as skipped and the rest go ahead.
- **Health (spec 9.8).** Reports per day (UTC, zero days included), cases opened, median seconds from opening to `first_action_at` (a state move out of `open`), cases still waiting for a first action, closed cases and how many of them have a later `reopened` or `continued_in` event (reopen rate = those over closed, so it stays between 0 and 1), appeals decided by outcome and appeals waiting.
- **Retention check (spec 9.9)** is read live from the hold columns, using the same conditions as the purge jobs: due messages with a hold or a held attachment (`PURGE_DUE_SQL`), removed attachments still held (`purge_removed_attachments`), large attachments past expiry with a hold (`expire_large_attachments`), draft or rejected submissions under a hold (all held ones in those states, not only the ones past the idle limit), plus holds in force and holds due for review. Since the integration it also shows the holds an erasure met and the sign-in purge (section 17.4).
- **Age metrics (spec 7).** Counts of age-restricted channels, series and titles, open child-safety cases, child-safety reports in the window and child-safety bans in force. The age-confirmation reset has no log, so migration 1140 adds `age_gate_resets` (a source `self` or `staff` and a time, no account) written in the same statement as the reset; the staff reset of `MOD-AGE-003` (section 17.3) writes `staff` in the same statement as its reset and lock.
- **Bans list (`MOD-BAN-003`).** `GET /admin/bans` also takes `category` (severity), `reason_category` (a spec 8 value, or `none` for bans made without one; an unknown value is a 400) and `older_than_days` / `newer_than_days`. `BanRecord` carries `reason_category`, which is stamped when a ban is made through a case.
### 17.2 Step 5: suspicion panel and evasion signals

Code: `sr-moderation::suspicion` (database), `sr-moderation::suspicion_rules` (pure rules and tests), routes in `sr-api/src/routes/moderation/suspicion.rs`, migration `1150_suspicion_review.sql`, job `moderation.suspicion_housekeeping` (singleton id 1150, daily), web `admin/sections/SuspicionPanel.tsx` and the Signals tab of Admin > Moderation.

- **Panel.** `GET /moderation/persons/{id}/suspicion` (`MANAGE_INVITES`, logged as `moderation.suspicion.view`): level and thresholds, the history, banned accounts below the Person (up to six invites down) with severity and `reason_category`, the invite path to the root for each account, the automatic cases, and the evasion signals only when the viewer also holds `MANAGE_ACCOUNTS` (they are IP-derived). Clearing stays `POST /admin/persons/{id}/clear-suspicion`; the reason now goes into the suspicion event (`cleared by staff: <reason>`), the panel shows it and the open automatic case gets a `suspicion_cleared` timeline entry. Events are never deleted.
- **Automatic case.** `AdminService::ban_person` reports a serious-ban crossing of the freeze or escalation threshold (the ban moved the level over it, not "is at or above") to a `SuspicionObserver`; `Moderation` implements it. One automatic case per Person is open at a time (`moderation_cases.auto_kind`, unique while not dismissed or closed): the freeze opens it, a later escalation upgrades it to `suspicion_escalation` and `serious` instead of opening a second. Platform-routed, category `other`, linked (`linked_case_id`) to the newest case about the banned invitee, assigned to the senior staff member with the fewest open cases (accounts whose roles together hold both `MANAGE_CASES` and `MANAGE_TAKEDOWNS`, D-210); unassigned when there is none. The case summary and timeline name no invitee in text the inviter can see; the case is staff-only. A failure of the observer is logged and never fails the ban.
- **Inviter notice.** Only that invite creation is paused for review: the Invites screen text and one system DM when the freeze is crossed (not at the escalation), both from `INVITER_NOTICE`. Neither says why, which invitee, or that a ban happened. A paused inviter's open codes still answer the generic "invite unavailable" on redemption. Clearing the suspicion sends the mirror DM "Invite creation is available again." (`INVITER_CLEARED_NOTICE`) once, when the clear takes the Person out of the pause and no hand freeze remains on the account; a clear that leaves invites paused sends nothing (D-345).
- **Evasion signals.** `evasion_signals` rows are review items about a pair (the Person, a banned Person), kinds `shared_login_ip`, `shared_invite_lineage`, `new_account_after_ban`. Rules (`suspicion_rules`): addresses count only from successful sign-ins inside 180 days and only when between two and four Persons used the address (more is a shared network); invited by a banned Person's account stands alone, "same inviter as a banned Person" and "created within 14 days after the ban" need a second kind of evidence for the same pair; at most ten signals per scan. A signal stores counts and words, never an address. The addresses are read live from `login_events` when staff open the signal (`GET /moderation/evasion-signals/{id}`, `MANAGE_ACCOUNTS`, access-logged as `moderation.evasion.detail`), so what retention or account deletion (phase 18: `login_events.ip` and session addresses blanked) removed is gone from there too. List, scan and review are logged too. Reviewing (`dismissed` or `confirmed`, reason required) changes the signal only; a ban is its own `PLATFORM_BAN` decision. Nothing bans, suspends, freezes or hides anyone automatically. The shared-network cut-off and the "soon after a ban" window are the platform settings `moderation.shared_ip_max_persons` (4) and `moderation.new_account_after_ban_days` (14), read by every scan and by the signal detail (D-346); the 180-day window stays a constant. Confirming a signal stores `evasion_signals.detail_snapshot` (the kinds raised for the pair with their counts, the number of shared addresses, the first and last overlap dates, the window; no address) and, when the Person has an open automatic case or the signal is linked to a case, adds a `case_evidence` row of kind `evasion_signal` with the same JSON; the detail route returns the snapshot when the live rows are gone (D-347). `POST /moderation/evasion-signals/{id}/link-case` (`MANAGE_CASES`, logged `moderation.evasion.link_case`) fills `evasion_signals.case_id` once; the web "Open case" button prefills category `ban_evasion`, the signal's Person and a first note with no address (D-348). `GET /moderation/evasion-signals/count` (`MANAGE_ACCOUNTS`, logged) feeds the Review hub tile. Admin > Moderation is visible to `MANAGE_ACCOUNTS` holders, who see only the Signals tab. A refused re-registration by a banned Person writes a `reregistration_refused` suspicion event on that Person (the key kind, never the value, and the inviter's Person id) and names the inviter in the existing `banned_person_attempt` staff alert; nothing is raised against the inviter.
- **Person links (D-349 to D-351, migration 1152).** When a link empties a Person, its signals follow its cases and suspicion events to the surviving Person. A signal that would become a pair of one Person with itself, or that duplicates one the survivor already has for the same banned Person and kind, is kept and marked folded (`folded_at`, `folded_from_person_id`), never deleted; the once-per-pair rule applies to unfolded rows. A folded signal that is still open is closed by the fold: a self-pair as `confirmed` (the link is that finding), a duplicate as `dismissed` with the reason naming the surviving signal; `reviewed_by` stays empty (the system), and no snapshot or case evidence is written. A signal staff had already reviewed keeps its review. The list, the panel and the detail show the fold (`folded_from_person_id`, "Folded (Person n)"), and the detail of a self-pair reads no addresses. When both Persons hold an open automatic case, the survivor's stays automatic; the other loses `auto_kind`, links to it and gets a `suspicion_folded` event, and the panel keeps listing it with "folded into case n" (`folded_into_case_id`, a link to `/admin/moderation?case=n`).
- **Housekeeping.** The daily job deletes `login_events` older than the 180-day window (doc 09 promised it, nothing enforced it before) and scans the Persons who signed in during the last 30 hours and are not banned.
- **Reports count in the Review hub (P20).** `GET /moderation/dashboard/inbox/count` answers the three inbox figures (`groups`, `reports`, `oldest_seconds`) on their own, `MANAGE_CASES`, access-logged as `moderation.inbox.count`; the hub shows "n reports are waiting for someone to pick them up" next to the Signals tile, linking to `/admin/moderation?tab=dashboard` (a new deep link). The count is the D-339 reading (state `received`, case `open`, no assignee). **Not built.** A matching Discord identity as a signal is closed as designed (D-348): D-030 makes the Discord id the Person key, so registration with a banned Person's id is refused at the door and the refusal is visible to staff (above).
### 17.3 Age tools and the last three data-subject rights

How sections 6 and 7 are read where the text left a detail open. All of it is a project default for the owner's lawyer to check (D-294, D-295, D-336).

- **Migration 1160.** `accounts.age_locked_at` and `age_locked_by`; `moderation_holds.erasure_request_id`, `erasure_flagged_at`, `erasure_decision`, `erasure_basis`, `erasure_decided_by`, `erasure_decided_at`; `data_requests.activity_hidden_at`, `activity_hidden_by`, `activity_hidden_reason`; and `activity_shares()` (0797) now also answers false while an active request has hidden activity.
- **Marking (MOD-AGE-001).** `POST /moderation/age/restrictions {kind, id, restricted, reason, case_id?}`. `kind` is `channel` (`channels.nsfw`), `library_series` or `cinema_title` (`age_restricted`). Allowed with `MANAGE_CASES` or `DELETE_CONTENT`, and with `REVIEW_READING` for a series or `REVIEW_MEDIA` for a title. A server moderator cannot (they have the channel settings, and `mark_nsfw` stays a recordable action). A category, a thread (it follows its parent) and a DM cannot carry the mark. The access log gets `moderation.age.restrict` or `moderation.age.unrestrict`; with a case, the timeline gets `age_restriction_set` and a case being worked moves to `actioned`. A channel change also sends `CHANNEL_UPDATE` and writes a guild audit row (channel update, change `nsfw`, reason "Platform staff: age restriction"); no new audit action id. The search index of the library and cinema is rebuilt from Postgres at boot, so its age flag used to follow only at the next rebuild. Since P20 a change of a series or title refreshes its index entry in the same request (`ItemIndexSink`, implemented in `sr-server` over `LibraryService::reindex_one` and `CinemaService::reindex_one`; a failed refresh is logged and the boot rebuild catches up), so the "hide 18+" search preference follows at once; opening a title or series reads the column as before. **Item pages (P20).** Staff with a bit that route accepts see a "Mark 18+" or "Remove 18+ mark" button on the Library series page and the Cinema title page; it asks for a reason and calls this route.
- **Misplaced NSFW (MOD-AGE-002).** The category `nsfw_policy` is the report category. From its case: delete the message, mark the channel, warn the author. "Move" has no Discord counterpart, so it is delete plus a warning that names an age-restricted channel. **Closed by decision (P20):** a "repost to channel X, then delete the original" action is not built. The spec only says "move or delete", a repost would put the content under the moderator's or the bot's name with new ids, drop reactions, replies and attachments' provenance, and would copy the very content a report calls unsuitable into a second place; delete plus warn is the conservative default and stays.
- **Underage (MOD-AGE-003).** `POST /moderation/age/underage {account_id, band, note, case_id?}` (`MANAGE_CASES`). `under_18`: age confirmation reset and locked (`POST /sr/age-gate` ignores "yes" while the lock is on; "no" is still recorded), the account is told by system DM. `under_13` (below the minimum registration age): the same, and the account is suspended through the admin service first (`MANAGE_ACCOUNTS`; the audit reason starts "other:"; a refusal changes nothing). The inviter's system DM says only that the invitee, by username, did not meet the entry rules and was suspended; never the age. `POST /moderation/age/underage/{id}/lift` removes the lock. Since D-341 the under-18 DM names the reason and points at the staff contact on the Help page (the age-gate 403 says the same last sentence), and an `under_13` handling also opens an erasure request in the data-request queue (kind `erasure`, state `verified` by the acting staff member, note "below the minimum registration age (D-341)", due date from `compliance.data_request_deadline_days`; one active erasure request per account, so an open one is reported instead). Nothing runs it: staff run or decline it from `/admin/data-requests` (holds are flagged, MOD-DSR-005; the retained list applies, D-318, D-326). The case timeline event `underage_handled` and the outcome carry the request id. A suspension is lifted on the account as usual. No `needs legal escalation` flag: the spec does not suggest one, and mandatory external reporting waits on the owner's lawyer (D-336 h).
- **Previews (MOD-AGE-004).** `sr_chat::sensitive::embeds_stay_behind(source, destination)`: a followed announcement channel (crosspost) and a forward drop the embeds, and set `SUPPRESS_EMBEDS` on a crosspost, when the source is age-restricted and the destination is not. Search, pins and the gateway already withhold an age-restricted channel from accounts that have not confirmed. Not covered: a push or mail preview line (they carry text, not embeds).
- **Hold after an erasure (MOD-DSR-005).** `run_erasure` flags every hold still keeping a message or attachment of the account, writes `erasure_hold_flagged` on each hold's case, and the outcome names the held rows, the hold count and the cases. Nothing is released. Staff decide on the Holds tab: release (existing) or `POST /moderation/holds/{id}/retain {basis}` (required legal basis, case event `erasure_hold_retained`, access log). The flag clears on either.
- **Restriction (MOD-DSR-006).** `POST /admin/data-requests/{id}/restriction {hide, reason}`. While the request is open, verified or running, the account's cinema and library sharing, watching presence, scoped aggregates and recommendations read as "does not share". It ends when the request is completed or declined, or when staff show it again. Since D-343 the requester is told by system DM (best effort, after the change commits) when it is applied, when staff lift it, and when the request closes while it applies (a decline, a finished export; an erasure deletes the account, so there is nobody to tell). Each notice is an access-log row `data_request.restriction_notice` with `member_notified` (as the extension notice, D-327); `restriction_notified_at` and `restriction_notice_failed` (migration 1161) let the queue ask staff to use the intake channel when a DM did not arrive. The scope stays discovery only (D-343). There is no TV reader of `activity_shares` yet, and the member directory and message search are not hidden.
- **Rectification (MOD-DSR-007).** `POST /admin/data-requests/{id}/rectify {person_id?, reason}`: link the requester's account under `person_id`, or split it off into a new Person. Needs `MANAGE_TAKEDOWNS` and `MANAGE_ACCOUNTS`; refused while a ban involves either Person. This is D-342: the intersection of "may read the request" and "may change the Person graph". A `MANAGE_ACCOUNTS`-only holder makes the same correction on the Persons page. The log has `person.link` or `person.unlink` and `data_request.rectify`.

### 17.4 How the purge jobs of the three steps meet (integration)

- **Sign-in history (D-347).** `moderation.suspicion_housekeeping` deletes `login_events` older than 180 days with no hold exception, so it never skips a row and adds nothing to the "skipped by a hold" rows of the retention check. The check shows it separately: rows still older than the window (read on `login_events_created_idx`, capped at 10 000 like the other counts; 0 when the job keeps up), and the count and time of the last run with the backlog flag, which the job writes on its own row (`jobs.payload` of singleton 1150). Only `MANAGE_CASES` holders see it, with the rest of the retention check.
- **Nothing else reads old sign-ins.** The dashboard counts no sign-in data. The age tools do not use `login_events`. A data export is taken when it runs, so it lists what is inside the window at that moment. A restriction (MOD-DSR-006) hides shared activity and does not stop the purge (it is storage limitation, not processing the member objected to). Account deletion still blanks the addresses of the rows inside the window (phase 18). A confirmed signal keeps its no-address snapshot (D-347), so the purge removes nothing a case relies on.
- **Holds an erasure met (MOD-DSR-005).** The rows such a hold keeps are already in the hold counts above; the check adds how many of those holds still wait for staff to release them or retain the rows with a basis.
- **Person links (MOD-DSR-007 and the Persons page).** Folding an emptied Person into another re-points its suspicion events, cases, requests, takedown rows and evasion signals. Migration 1152: a signal between the two Persons that are merged, or one the target already has for the same banned Person and kind, is kept and marked `folded_at` / `folded_from_person_id`, never deleted; the once-per-pair rule applies to rows that are not folded. When both Persons have an open automatic suspicion case, the target's stays automatic and the other becomes an ordinary case linked to it, with a `suspicion_folded` timeline event.

## 18. Implementation notes, waves 44 to 65

What the code does today for the parts of moderation and compliance that came after P19. Decision rows win over this text.

- **Graduated moderation (MOD-GRD-001, D-395, D-420 to D-424).** Code: `sr-moderation::graduated` and `graduated_rules`, routes in `sr-api/src/routes/moderation/graduated.rs`. `member_restrictions` holds warn, timeout, invite freeze, case freeze and sterilization; a member reads their own at `GET /sr/moderation/restrictions` and appeals once at `POST /sr/moderation/restrictions/{id}/appeal`; staff lift (`POST /admin/moderation/restrictions/{id}/lift`) or decide the appeal (`.../appeal-decision`). A serious ban opens a subtree case (`/admin/moderation/subtree-cases`, with `nodes/{account_id}/clear`, `freeze` and `ban`, and `close`). Sterilization and the branch action are two people's calls: one proposes at `POST /admin/moderation/subtree-cases/{id}/requests` (reason of at least 20 characters, step-up), another approves or rejects at `/admin/moderation/requests/{id}/approve` and `/reject`, and the Operator alone runs `POST /admin/moderation/branch-action`. A warning counts toward strike weight for 180 days; an account that is 7 days old with no messages and no voice time is frozen automatically and removed after 30 days unless staff clear it (job `moderation.restrictions`). `GET /moderation/transparency` shows the monthly counts to any signed-in member; a notice stores a category and two counts only.
- **Profile vouches (MOD-VCH-001, D-425 to D-429).** Table `profile_vouches` (migration 2130), routes in `sr-api/src/routes/vouch.rs` (`GET /users/{user_id}/vouches` and the give and take-back calls). The multiplier is 1.0, 1.5 or 3.0 by count and only lengthens an automatic penalty. They are separate from the Arcade's build vouches (`/activities/{id}/vouch`).
- **Takedown and delisting of storage mounts and shelves (BYOS-LEG-001, D-380).** The takedown register has the item kind `storage_object` (migration 1460, `sr-moderation::takedowns`); staff delist a whole mount (`POST /admin/storage/mounts/{id}/delist`, `/relist`) or one shelf object (`POST /admin/shelves/delist`, `/relist`), implemented in `sr-moderation::takedown_mounts`. The owner gets a direct message with the reason; the bucket is never touched. Delisting makes `sr-storage` refuse the key (`crates/sr-storage/src/scopes.rs`).
- **Erasure and holds.** An erasure is run by a staff member other than the one who verified the request, unless the Owner is the only holder of the bit (D-562, `crates/sr-admin/src/data_requests.rs`). Releasing a hold also deletes a group DM that has no recipients and no other held rows (D-559). What an erasure removes and keeps is stated in doc 09 section 1 (D-617).
- **Beta bug reports (D-647 to D-650)** are not a moderation case type: reports are read by `STAFF_BASIC` staff, each read is audited, and retention is in doc 09 section 1.
