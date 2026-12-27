# Spec — Submissions & Review Pipeline (shared)

Phases 4–6 · Crate `sr-review` · Decisions: D-081–D-083, D-062–D-064, D-074.

`sr-review` carries Cinema and Library content; application versions, Activity bundles and package versions keep their review state on the versioned object (D-258) and share the Review Queues page, the staff access log and the review conduct (no self-review, a note on rejection, a logged decider, a `#review-queue` card). This spec defines the shared mechanics. Section specs define the per-kind metadata.

**Switches (The Study reframe, D-400, D-404).** The member submission API (`/submissions`, `/submissions/*`, `/library/submissions/*`), the staff queue `/admin/review/queue` and `/admin/ingest-sources*` answer 404 while the platform switch `platform.ingest_queues` is off, and the requests board (`/requests*`) while `platform.requests_board` is off; both are off by default (`crates/sr-api/src/module_gate.rs:134-158`, `crates/sr-server/tests/feature_registry.rs:66`). Metadata lookup also needs `platform.external_metadata` (`crates/sr-server/src/lookup_wiring.rs:76`). The per-submission reviewer routes under `/admin/review/submissions/{id}` are not in that gate (only the queue list is).

## 1. Roles
| Actor | Can |
|---|---|
| Member | Create submissions, upload files, edit metadata while in `draft` or `changes_requested`, submit, withdraw |
| Direct publisher (`PUBLISH_MEDIA` / `PUBLISH_READING`) | Everything a member can, plus **Publish now** (skip review), plus edit/replace any published item |
| Reviewer (`REVIEW_*`) | Claim, preview, edit metadata, approve/reject individual items, request changes, add notes |

## 2. State machine
```
draft ──submit──► processing ──(jobs done)──► pending_review ──claim──► in_review
  ▲                   │ (job failure → draft with errors)          │
  │                   ▼                                            ├─approve all──► approved ──► published
  └──changes_requested◄────────────────request changes────────────┤
                                                                   ├─partial approve──► approved items published; rest → changes_requested or rejected
withdrawn ◄── submitter (any time before approved)                 └─reject──► rejected (files purged after 14 days)
```

A withdrawn submission's files are purged 14 days after withdrawal, like a rejected one's, unless held (D-1066). A submission reads and changes only its own chapters and uploads. Staff with the publish permission get a "Publish now" button (D-1107).
- `processing` runs kind-specific jobs: probe, thumbnails, page conversion, preview transcodes (a low-res 480p proxy so reviewers can watch before the full ladder), checksum, duplicate detection.
- **Per-item decisions:** each `submission_item` (episode, chapter, file) has its own state, so reviewers can approve 9 chapters and reject 1 (D-081).
- **Direct publish:** for publishers, `submit` with `publish_now = true` → processing → auto-approved, published, and logged.

## 3. Upload mechanics
- **Browser:** resumable multipart uploads (tus-like protocol implemented in Rust on top of S3 multipart; 64 MB parts, parallelism 4, resume after refresh using the IndexedDB upload ledger). Folder drag-and-drop uses `webkitdirectory` / DataTransferItem directory traversal.
- **Batch:** drop a whole season or series folder. The naming convention parser (see ingest-naming-conventions) proposes structure, which the user reviews in a tree editor before submitting.
- **Watched folders (staff):** `sr-server` polls configured paths (on the server or a mounted Storage Box). New files create draft submissions owned by a configured staff account.
- **Storage import (staff):** point at an S3 bucket/prefix or local path, preview the detected structure, then import.
- Rate limits for regular members (configurable, platform settings `submissions.daily_upload_bytes` and `submissions.max_open_per_member`, `crates/sr-server/src/review_jobs.rs`): 50 GB/day and 5 open submissions by default. Staff are unlimited (D-082).

## 4. Metadata editor (submitter and reviewer)
Two-pane layout: file tree (left) and form (right). Kind-specific fields (see the cinema and library specs). Common features:
- Auto-fill from filenames. Optional **metadata lookup** providers behind a feature flag and operator API keys (TMDB, AniList, MangaDex/MangaUpdates/ComicVine): "Fetch details" fills empty fields, and the user confirms each change.
- Artwork upload with crop (canvas crop dialog; the server re-encodes and caps the image), plus "pick frame from video" for stills (deferred). Slots: `cover` (Library series), `poster` and `backdrop` (Cinema title). Library series have no banner in this release.
- Validation summary (missing required fields, duplicates, unsupported files).

## 5. Reviewer workspace
- The queue and the detail name people (D-692, SEC-AUD-213): the queue answer and `GET /admin/review/submissions/{id}` carry `users`, the small user object (`id`, `username`, `global_name`, `avatar`) of each submitter and claimer on the page and of the account the `submitter` filter names even when no row matches, read in one lookup; a deleted account is absent. Rows, detail and the filter chip show `@username` (the id stays in the address, as the fallback and beside the name in the detail). A member's own routes carry no `users`. Queue filters (as built, D-691): kind, state, claim (mine or unclaimed), age, title and submitter (press a submitter in a row; a chip clears it; `?submitter=<account id>` in the address). Size and flag filters (possible duplicate, age-restricted, large) are not built: the API has no parameter for them and sorting by age does the work in a short queue.
- **Claim** (soft lock, 30 min, visible to other reviewers).
- Preview: video proxy player with frame scrub; reader preview of pages; package preview (theme applied live in a sandbox frame); app manifest diff.
- Duplicate panel: perceptual-hash matches (pages) and title/year/episode matches (video), with "merge into existing" and "mark as replacement."
- **Edit in place (D-255).** The reviewer who holds the live claim on a submission in `in_review` can fix the draft metadata (series fields, cover, chapter number, title and volume, remove a draft chapter) through the same submission routes the submitter uses (`PUT /submissions/{id}/library/...`, `POST /submissions/{id}/artwork/{kind}`); a stale claim is a 409 that names the holder, the submitter cannot edit while it is in review, and every reviewer write posts a `metadata_edited` timeline event naming the fields. `PUBLISH_*` stays required for the `/admin/library` and `/admin/cinema` writes to published content; credits stay the submitter's. The review page shows the editor as "Editing as reviewer".
- Decision: approve all / per item; request changes (requires a note, visible to the submitter); reject (reason template + note).
- Every decision posts a timeline event, notifies the submitter (DM from the system user + `SR_SUBMISSION_UPDATE`), and updates the Staff Server card.

## 6. Credits and leaderboards (D-074)
On publish, `contribution_credits` rows are inserted per **new** movie / episode / chapter, credited to the submitter. Replacements (same item id) and items merged as duplicates insert nothing. Unpublishing for cause revokes the credit.

## 7. Requests (non-bounty)
"Request a title" (Cinema) and "Request a series" (Library): title, year/author, link, note, and upvotes from other members. Requests appear in a public Requests board inside each section. Fulfilling a request through a submission links them and notifies requesters. A member can also claim an open request ("I'll upload this", `PUT|DELETE /requests/{id}/claim`, one claimant at a time). The one board is the Library's at `/library/requests` (`apps/web/src/library/routes.tsx:123`); the Cinema's Requests menu entry opens it, because the Cinema has no board of its own (`apps/web/src/cinema/Shell.tsx:122`). It is shown only while `platform.requests_board` is on. (Bounties are future-only, see future-bounties.)

## 8. Acceptance criteria
- [ ] A 40 GB season upload survives a browser refresh and resumes. _(built: multipart sessions `crates/sr-library/src/multipart.rs`, the IndexedDB ledger `apps/web/src/review/uploadManager.ts`, tested in `apps/web/src/review/__tests__/uploadManager.test.ts`; left: no recorded run of a 40 GB upload against a real bucket)_
- [ ] Reviewers can approve a subset of items and the rest return to the submitter with notes. _(built: per-item decisions, the approved items publish and a rejected item keeps the reviewer's note, `crates/sr-review/src/tests.rs:753`; left: a rejected item is not reopened for the submitter, it stays rejected on a published submission, unlike the "changes_requested" branch drawn in section 2)_
- [x] A direct publisher's upload is published without entering the queue, and appears in the audit log. _(`ReviewService::publish_now`, `crates/sr-review/src/service.rs:494`; audited as `review.publish_now`, `crates/sr-api/src/routes/review/reviewer.rs:323`; test `crates/sr-review/src/tests.rs:1308`)_
- [x] Re-uploading an existing episode as a replacement grants no contribution credit. _(`crates/sr-review/src/tests.rs:1285`; credits table `crates/sr-db/migrations/0700_review_credits_quota.sql`)_
- [x] A rejected submission's files are purged from storage after 14 days (job test). _(`PURGE_DAYS = 14`, `crates/sr-review/src/service.rs:49`; job `review.housekeeping` registered at `crates/sr-server/src/app.rs:2017`; tests `crates/sr-review/src/tests.rs:1489` and `crates/sr-db/tests/cinema_submissions.rs:462`)_ Withdrawn submissions are purged the same way (D-1066; `withdrawn_submissions_are_purged_after_14_days_once`, awaiting CI).

## 9. Implementation notes (phase 5 foundation)
What `sr-review` ships today, so the other kinds can plug in. Status per inventory item is in `docs/inventory/12-review.md`.

**Tables (migration 0290).** `submissions` (kind, submitter, state, title, summary, `ref_id`, payload, reviewer lease, decision), `submission_items` (per chapter/episode state: `pending`, `approved`, `rejected`, `published`), `submission_events` (timeline: state changes, public and internal notes, with the reason of each decision), `content_requests` and `content_request_votes`. `contribution_credits` came with migration 0700 (`0700_review_credits_quota.sql`).

**States.** `draft`, `submitted`, `in_review`, `changes_requested`, `approved`, `rejected`, `published`, `withdrawn`. (`processing` is not a state: Library file conversion runs in the existing `library.ingest` job while the submission is still a draft, and a submission cannot be submitted until its chapters have pages.) The transition table is `sr_review::machine`; every change goes through it and through a guarded `UPDATE` (state set and lease in the `WHERE`).

| Action | From | To | Who |
|---|---|---|---|
| submit | draft | submitted | submitter (kind checks must pass) |
| resubmit | changes_requested | submitted | submitter |
| publish now | draft, changes_requested (approved: a retry) | approved, then published | submitter holding the kind's publish permission. The submission is claimed first (D-618, SEC-AUD-121), so a racing withdraw wins completely or gets a Conflict; a failed publish leaves it approved and the submitter retries. A retry of a submission a reviewer approved publishes only what the reviewer approved (D-624) |
| withdraw | draft, submitted, in_review, changes_requested | withdrawn | submitter |
| claim | submitted, in_review (free or expired lease) | in_review | reviewer of the kind, never the submitter |
| release | in_review | submitted | the claim holder |
| request changes / reject | in_review | changes_requested / rejected | claim holder, reason required |
| approve | in_review | approved, then published by the kind | claim holder |
| publish (retry) | approved | published | reviewer of the kind |

**Roles (doc 07).** A kind names its review permission and its publish permission: `library.*` use `REVIEW_READING` (Library Curator, Owner) and `PUBLISH_READING`. A reviewer cannot review their own submission. A live claim lasts 30 minutes; the holder renews it by claiming again; anyone with the publish permission can take over a live claim. Decisions need the caller's live claim.

**Kinds.** `sr_review::SubmissionKind`: `create` (validate the payload, create the draft content), `items`, `validate` (problems block submitting), `preview` (what reviewers see; also stored with every submit so a resubmit can be diffed), `publish` (idempotent). Library kinds live in `sr-library::submissions`: `library.series` (a new series: payload is the series fields plus optional `language`, `edition_label`) and `library.items` (new chapters for a published series: payload `{ series_id, edition_id? }`). Members build the draft with `LibraryDraftOps`: the same catalog writes and the same presigned-PUT upload and `library.ingest` job as publishers, scoped to the submission's own series and only while it is a draft or has changes requested. A member cannot set a cover or a storage key; a reviewer or publisher sets the cover afterwards. Approving publishes the series (new series) and every approved chapter through the Library service; if that fails the submission stays `approved`, a reviewer-only `publish_failed` note is added and `publish` retries.

**REST.** Member: `GET|POST /submissions`, `GET|PATCH /submissions/{id}`, `/preview`, `/submit`, `/withdraw`, `/comments`, `GET /submissions/kinds`, `GET /submissions/quota`, `POST /submissions/naming/parse` (the naming tester), `GET /submissions/{id}/credits`; Cinema drafts under `/submissions/{id}/cinema/*` (draft, title, episodes, files, uploads); Library drafts under `/submissions/{id}/library/*` (series, chapters, pages, uploads). Reviewer (staff session): `GET /admin/review/queue`, `GET /admin/review/submissions/{id}` (with internal notes), `/preview`, `/claim`, `/release`, `/comments`, `PUT .../items/{item}`, `/request-changes`, `/reject`, `/approve`, `/publish`, `/publish-now`, `/credits`, `/revoke-credits`, `/duplicates`, `/media`. Queue filters: `kind`, `state`, `claimed=mine|unclaimed`, `submitter`, `q`, `min_age_hours`, `sort=submitted|updated|title`, `order`, `limit`, `offset`. Requests: `GET|POST /requests`, `PUT|DELETE /requests/{id}/vote`, `PUT|DELETE /requests/{id}/claim`, `POST /requests/{id}/fulfil`, `POST /admin/review/requests/{id}/decline`.

**Audit.** Every reviewer action (`review.claim`, `review.release`, `review.item`, `review.request_changes`, `review.reject`, `review.approve`, `review.publish`, `review.publish_now`, `review.request.decline`, and the credit and duplicate actions) is appended to the staff access log with the submission as target and the kind and reason as detail. The timeline (`submission_events`) carries the same decisions for the submitter.

**Limits.** A member may have 5 open submissions (staff are exempt; the platform setting `submissions.max_open_per_member`) and 10 open requests (`MAX_OPEN_REQUESTS`, `crates/sr-review/src/service.rs:26`). Bytes per day (REV-CORE-008) is enforced since phase 11 (50 GB per UTC day by default, the setting `submissions.daily_upload_bytes`, `GET /submissions/quota`, staff exempt); each upload is also bounded by `library.ingest.max_upload_mb`.

**Not built at phase 5, built since** (see section 10 and the 12-review inventory): the Cinema kind (`sr-cinema` `CinemaKind`) and package approval from the `#review-queue` card; contribution credits (section 6, CIN-SOC-003); the system-user DM on decisions and the Staff Server `#review-queue` card (REV-CORE-007); the purge and stale-draft jobs (`review.housekeeping`, REV-CORE-009); resumable multipart uploads, duplicate detection and metadata lookup (phase 13); the requests board UI (`/library/requests`, REV-REQ-002).

## 10. Phase 13 additions
- **Resumable uploads (section 3).** `UploadRequest.multipart = true` opens a multipart session (parts of 64 MB, parallelism 4 in the browser, URLs valid 6 hours). `GET /admin/library/uploads/{id}/parts` and `GET /submissions/{id}/library/uploads/{id}/parts` report what arrived and give fresh URLs for the rest; `DELETE` cancels. `complete` asks the store for its parts, checks their sizes against the announced size and assembles the object, so the browser never reads ETags. A stored part larger than its part may be, or numbered beyond the announced count, ends the upload the first time the server sees it, at `parts` or at `complete` (D-772, SEC-AUD-290): the store's upload is aborted, the upload fails with the text "A part of this upload was larger than announced. The upload has ended; start a new one." and the answer is `409` with that text; a part that is too small can be sent again. The browser ledger is IndexedDB (`review/uploadManager.ts`). An upload the server has ended (a `409` at `parts` or `complete`) is marked ended in the ledger, keeps the server's sentence, and is never asked about again, neither at page load nor from the row's button (D-781, SEC-AUD-293); while the page still holds the file the button starts a new upload of that file ("Upload {name} again") and the old row goes once the new slot exists, and after a refresh the ledger no longer holds the file, so the row says to choose the file again and offers only remove. Any other failure (a part that would not send, the network, a 5xx) is still retried on the same upload. Off with `SR_MEDIA_SINGLE_PUT=1`.
- **Archive pre-inspection.** `GET .../uploads/{id}/inspect` lists an archive without converting it (`sr_library::ingest::inspect`).
- **Ingest sources.** `[ingest] roots` lists the folders staff may point a source at; `/admin/ingest-sources` (CRUD, `dry-run`, `scan`); job `library.sources` polls watched folders every 30 s (each source has its own interval). Imports create draft submissions for the source owner; nothing is published.
- **Metadata lookup.** `[lookup]` turns providers on (`anilist`, `mangadex`, `mangaupdates` need no key; `tmdb_api_key`, `comicvine_api_key`), the platform setting `review.lookup.enabled` gates them at run time; `GET /submissions/lookup/providers`, `GET /submissions/lookup`.
- **Duplicates.** `GET /submissions/{id}/duplicates`, `GET /admin/review/submissions/{id}/duplicates`, `PUT /admin/review/submissions/{id}/duplicate`.
- **Review media.** `GET /admin/review/submissions/{id}/media` gives the signed 480p proxy per video.
- **Package card (p17, M-11, D-301).** The `#review-queue` card of a package version has an Approve button (`sr:package-approve:<version_id>`) beside the link to the review page; pressing it runs `PackageService::decide(Approve)` as the presser (needs `REVIEW_PACKAGES`; refused for the package's author with the toast "You cannot review your own package."; a second press answers "Already decided."; access-logged as `developer.package_approve`) and the usual outcome event closes the card ("Approved by @x"). Reject stays a link to the review page's dialog.
- **Review card.** The `#review-queue` card shows the cover or poster and has a Request changes button (`sr:review-changes:<id>`).
