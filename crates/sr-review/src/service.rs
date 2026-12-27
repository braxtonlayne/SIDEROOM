//! The review service: submitter actions (create, edit, submit, withdraw, resubmit),
//! reviewer actions (claim, release, comment, decide, publish) and the listings. Permission
//! checks, the state machine and the lease rules live here; kinds only know their content.

use std::sync::Arc;

use serde_json::{Value, json};
use sr_core::{Clock, PlatformPermissions as P};

use crate::error::{ReviewError, ReviewResult};
use crate::kind::{KindRegistry, SubmissionKind};
use crate::machine::{self, Action};
use crate::model::*;
use crate::repo::{
    ClaimPatch, LeaseGuard, NewEvent, NewItem, NewSubmission, SubmissionRepository, Transition,
};

/// Snowflake source.
pub type IdSource = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Reviewer lease length (spec section 5: soft lock, 30 minutes).
pub const LEASE_MS: i64 = 30 * 60 * 1000;
/// Open submissions a member may have at once; staff are exempt (D-082).
pub const MAX_OPEN_PER_MEMBER: i64 = 5;
/// Open requests a member may have at once.
pub const MAX_OPEN_REQUESTS: i64 = 10;
/// Default bytes a member may reserve for upload per UTC day (D-196: 50 GiB); staff exempt. The
/// platform setting `submissions.daily_upload_bytes` overrides it (`0` = unlimited).
pub const MAX_UPLOAD_BYTES_PER_DAY: i64 = 53_687_091_200;

/// Where the daily upload allowance comes from (the platform setting
/// `submissions.daily_upload_bytes`, D-196). `0` or less means unlimited.
#[async_trait::async_trait]
pub trait AllowanceSource: Send + Sync {
    async fn daily_upload_bytes(&self) -> i64;
    /// Open submissions a member may have at once (the platform setting
    /// `submissions.max_open_per_member`); staff are exempt.
    async fn max_open_per_member(&self) -> i64 {
        MAX_OPEN_PER_MEMBER
    }
}
const DAY_MS: i64 = 86_400_000;
/// Idle days before a draft owner is warned, then before the draft is abandoned.
pub const STALE_WARN_DAYS: i64 = 23;
pub const ABANDON_DAYS: i64 = 30;
/// Days a warning must have stood before its draft is abandoned.
pub const ABANDON_GRACE_DAYS: i64 = 3;
/// Days after a rejection before the files are purged.
pub const PURGE_DAYS: i64 = 14;
const SWEEP_BATCH: u32 = 200;
const MAX_REASON: usize = 4000;

/// Delivers `SR_SUBMISSION_UPDATE` to the sessions of some accounts (implemented over the
/// event bus by `sr-api`). Delivery is best effort: the REST reads are the truth.
#[async_trait::async_trait]
pub trait ReviewEvents: Send + Sync {
    async fn emit(&self, users: Vec<i64>, payload: Value);

    /// A submission entered review (`outcome: None`) or reached `outcome`; the Staff Server's
    /// `#review-queue` card follows (G-68). Does nothing unless the implementation cares.
    async fn card(&self, _submission_id: i64, _outcome: Option<&str>) {}

    /// A plain direct message from the system user to the submitter about a decision
    /// (REV-CORE-007). Does nothing unless the implementation can deliver one.
    async fn dm(&self, _user: i64, _text: String) {}
}

/// The system DM that tells a submitter about a decision, or `None` for events that only show up
/// in the submission timeline (comments, claims, warnings).
fn decision_text(s: &Submission, kind: &str, reason: Option<&str>) -> Option<String> {
    let title = if s.title.trim().is_empty() {
        "your submission".to_owned()
    } else {
        format!("\"{}\"", s.title.trim())
    };
    let note = reason
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(|r| format!(" Note from the reviewer: {r}"))
        .unwrap_or_default();
    Some(match kind {
        "approved" => format!("Good news: {title} was approved.{note}"),
        "published" => format!("{title} is now published. Thank you for contributing!"),
        "rejected" => format!("{title} was not accepted.{note}"),
        "changes_requested" => format!("Reviewers asked for changes to {title}.{note}"),
        "abandoned" => format!("{title} was closed because it sat untouched for too long."),
        _ => return None,
    })
}

/// Whose hand a draft metadata write is made with (D-255).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditAs {
    Submitter,
    Reviewer,
}

/// The acting account and its platform permissions (empty for a plain member).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caller {
    pub user_id: i64,
    pub permissions: P,
}

impl Caller {
    pub fn member(user_id: i64) -> Self {
        Self {
            user_id,
            permissions: P::empty(),
        }
    }

    pub fn is_staff(self) -> bool {
        !self.permissions.is_empty()
    }
}

#[derive(Clone)]
pub struct ReviewService {
    repo: Arc<dyn SubmissionRepository>,
    kinds: KindRegistry,
    clock: Arc<dyn Clock>,
    ids: IdSource,
    events: Option<Arc<dyn ReviewEvents>>,
    allowance: Option<Arc<dyn AllowanceSource>>,
}

fn reason_text(raw: Option<&str>, required: bool, what: &str) -> ReviewResult<Option<String>> {
    let t = raw.map(str::trim).filter(|t| !t.is_empty());
    match t {
        None if required => Err(ReviewError::Invalid(format!("{what} needs a reason"))),
        None => Ok(None),
        Some(t) if t.chars().count() > MAX_REASON => Err(ReviewError::Invalid(format!(
            "the reason is limited to {MAX_REASON} characters"
        ))),
        Some(t) => Ok(Some(t.to_owned())),
    }
}

impl ReviewService {
    pub fn new(
        repo: Arc<dyn SubmissionRepository>,
        kinds: KindRegistry,
        clock: Arc<dyn Clock>,
        ids: IdSource,
    ) -> Self {
        Self {
            repo,
            kinds,
            clock,
            ids,
            events: None,
            allowance: None,
        }
    }

    /// Read the daily upload allowance from a platform setting instead of the default.
    pub fn with_allowance(mut self, a: Arc<dyn AllowanceSource>) -> Self {
        self.allowance = Some(a);
        self
    }

    /// The open-submission cap for members.
    async fn open_limit(&self) -> i64 {
        match &self.allowance {
            Some(a) => a.max_open_per_member().await.max(1),
            None => MAX_OPEN_PER_MEMBER,
        }
    }

    /// The daily allowance in bytes; `None` when unlimited.
    async fn daily_limit(&self) -> Option<i64> {
        let n = match &self.allowance {
            Some(a) => a.daily_upload_bytes().await,
            None => MAX_UPLOAD_BYTES_PER_DAY,
        };
        (n > 0).then_some(n)
    }

    pub fn with_events(mut self, e: Arc<dyn ReviewEvents>) -> Self {
        self.events = Some(e);
        self
    }

    pub fn kinds(&self) -> &KindRegistry {
        &self.kinds
    }

    pub fn kind_infos(&self) -> Vec<KindInfo> {
        self.kinds.list()
    }

    fn now(&self) -> i64 {
        self.clock.now_unix_ms()
    }

    fn event(
        &self,
        kind: &str,
        actor: i64,
        body: Option<String>,
        internal: bool,
        data: Value,
    ) -> NewEvent {
        NewEvent {
            id: (self.ids)(),
            kind: kind.to_owned(),
            actor_id: Some(actor),
            body,
            internal,
            data,
        }
    }

    async fn load(&self, id: i64) -> ReviewResult<Submission> {
        self.repo
            .get(id)
            .await?
            .ok_or(ReviewError::NotFound("submission"))
    }

    /// The submission when `user` is its submitter; anyone else gets "unknown".
    async fn load_own(&self, user: i64, id: i64) -> ReviewResult<Submission> {
        let s = self.load(id).await?;
        if s.submitter_id == Some(user) {
            Ok(s)
        } else {
            Err(ReviewError::NotFound("submission"))
        }
    }

    /// The submission and its kind when `c` may review that kind.
    async fn load_for_review(
        &self,
        c: Caller,
        id: i64,
    ) -> ReviewResult<(Submission, Arc<dyn SubmissionKind>)> {
        let s = self.load(id).await?;
        let kind = self.kinds.get(&s.kind)?.clone();
        need(c, kind.review_permission())?;
        Self::ever_sent(&s)?;
        Ok((s, kind))
    }

    /// A submission that was never sent for review (a draft, or one withdrawn while still a draft) is its
    /// submitter's alone: to a reviewer it does not exist.
    fn ever_sent(s: &Submission) -> ReviewResult<()> {
        if s.submitted_at_ms.is_some() {
            Ok(())
        } else {
            Err(ReviewError::NotFound("submission"))
        }
    }

    /// A reviewer never decides their own submission.
    fn not_own(c: Caller, s: &Submission) -> ReviewResult<()> {
        if s.submitter_id == Some(c.user_id) {
            Err(ReviewError::Forbidden(
                "you cannot review your own submission".into(),
            ))
        } else {
            Ok(())
        }
    }

    async fn card(&self, s: &Submission, outcome: Option<&str>) {
        if let Some(ev) = &self.events {
            ev.card(s.id, outcome).await;
        }
    }

    async fn notify(&self, s: &Submission, kind: &str, extra: Value) {
        let (Some(ev), Some(user)) = (&self.events, s.submitter_id) else {
            return;
        };
        let extra_reason = extra
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut p = json!({
            "type": kind,
            "submission_id": s.id.to_string(),
            "kind": s.kind,
            "state": s.state.as_str(),
            "title": s.title,
            "at_ms": self.now(),
        });
        if let (Some(m), Value::Object(x)) = (p.as_object_mut(), extra) {
            m.extend(x);
        }
        ev.emit(vec![user], p).await;
        if let Some(text) = decision_text(s, kind, extra_reason.as_deref()) {
            ev.dm(user, text).await;
        }
    }

    async fn detail(
        &self,
        s: Submission,
        include_internal: bool,
    ) -> ReviewResult<SubmissionDetail> {
        let mut events = self.repo.events(s.id).await?;
        if !include_internal {
            events.retain(|e| !e.internal);
        }
        let kind_label = self
            .kinds
            .get(&s.kind)
            .map(|k| k.label().to_owned())
            .unwrap_or_else(|_| s.kind.clone());
        Ok(SubmissionDetail {
            items: self.repo.items(s.id).await?,
            events,
            kind_label,
            submission: s,
        })
    }

    /// Why a guarded write matched nothing: the state moved, or the lease is not the caller's.
    async fn why_not(&self, id: i64, a: Action) -> ReviewError {
        match self.repo.get(id).await {
            Ok(Some(s)) => match machine::next(s.state, a) {
                Err(e) => e,
                Ok(_) => ReviewError::Conflict(
                    "you do not hold the review claim on this submission".into(),
                ),
            },
            Ok(None) => ReviewError::NotFound("submission"),
            Err(e) => e,
        }
    }

    // ---- submitter ----------------------------------------------------

    /// Start a submission. `c.permissions` only matters for the rate limit (staff exempt).
    pub async fn create(
        &self,
        c: Caller,
        input: CreateSubmission,
    ) -> ReviewResult<SubmissionDetail> {
        let kind = self.kinds.get(&input.kind)?.clone();
        if !c.is_staff() {
            let limit = self.open_limit().await;
            if self.repo.count_open(c.user_id).await? >= limit {
                return Err(ReviewError::Conflict(format!(
                    "you can have {limit} open submissions at a time; finish or withdraw one first"
                )));
            }
        }
        let summary = input.summary.trim().to_owned();
        if summary.chars().count() > 4000 {
            return Err(ReviewError::Invalid(
                "the summary is limited to 4000 characters".into(),
            ));
        }
        let draft = kind.create(c.user_id, &input.payload).await?;
        let title = input
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map_or(draft.title.clone(), str::to_owned);
        if title.is_empty() || title.chars().count() > 200 {
            return Err(ReviewError::Invalid(
                "the title must be 1 to 200 characters".into(),
            ));
        }
        let new = NewSubmission {
            id: (self.ids)(),
            kind: input.kind.clone(),
            submitter_id: c.user_id,
            title,
            summary,
            ref_id: draft.ref_id,
            payload: draft.payload,
        };
        let ev = self.event("created", c.user_id, None, false, json!({}));
        let s = self.repo.create(&new, &ev).await?;
        self.detail(s, false).await
    }

    pub async fn update(
        &self,
        user: i64,
        id: i64,
        patch: UpdateSubmission,
    ) -> ReviewResult<SubmissionDetail> {
        let s = self.load_own(user, id).await?;
        if !machine::editable(s.state) {
            return Err(ReviewError::Conflict(format!(
                "a {} submission cannot be edited",
                s.state.as_str().replace('_', " ")
            )));
        }
        let title = match patch.title.as_deref().map(str::trim) {
            Some(t) if t.is_empty() || t.chars().count() > 200 => {
                return Err(ReviewError::Invalid(
                    "the title must be 1 to 200 characters".into(),
                ));
            }
            other => other,
        };
        let summary = patch.summary.as_deref().map(str::trim);
        if summary.is_some_and(|t| t.chars().count() > 4000) {
            return Err(ReviewError::Invalid(
                "the summary is limited to 4000 characters".into(),
            ));
        }
        let ev = self.event("edited", user, None, false, json!({}));
        let s = self
            .repo
            .update_fields(id, title, summary, &ev)
            .await?
            .ok_or_else(|| {
                ReviewError::Conflict("the submission can no longer be edited".into())
            })?;
        self.detail(s, false).await
    }

    /// Items and blocking problems of a submission, from its kind.
    async fn check_ready(
        &self,
        s: &Submission,
        kind: &dyn SubmissionKind,
    ) -> ReviewResult<Vec<NewItem>> {
        let current = self.repo.items(s.id).await?;
        let items = kind.items(s, &current).await?;
        let problems = kind.validate(s, &items).await?;
        if problems.is_empty() {
            Ok(items)
        } else {
            Err(ReviewError::NotReady(problems))
        }
    }

    async fn sync_items(
        &self,
        id: i64,
        items: Vec<NewItem>,
        reset_rejected: bool,
    ) -> ReviewResult<()> {
        let rows: Vec<(i64, NewItem)> = items.into_iter().map(|i| ((self.ids)(), i)).collect();
        self.repo.sync_items(id, &rows, reset_rejected).await?;
        Ok(())
    }

    /// Submit a draft, or resubmit one with requested changes. The kind's checks run first.
    pub async fn submit(&self, user: i64, id: i64) -> ReviewResult<SubmissionDetail> {
        let s = self.load_own(user, id).await?;
        let kind = self.kinds.get(&s.kind)?.clone();
        let action = if s.state == SubmissionState::ChangesRequested {
            Action::Resubmit
        } else {
            Action::Submit
        };
        machine::next(s.state, action)?;
        let items = self.check_ready(&s, kind.as_ref()).await?;
        self.sync_items(id, items, action == Action::Resubmit)
            .await?;
        let snapshot = kind.preview(&s, &self.repo.items(s.id).await?).await?;
        let ev = self.event(
            if action == Action::Resubmit {
                "resubmitted"
            } else {
                "submitted"
            },
            user,
            None,
            false,
            json!({ "snapshot": snapshot }),
        );
        let t = Transition {
            from: machine::sources(action).to_vec(),
            to: machine::next(s.state, action)?,
            claim: ClaimPatch::Clear,
            lease: LeaseGuard::None,
            stamp_submitted: true,
            decision: None,
            stamp_published: false,
            now_ms: self.now(),
        };
        let s = match self.repo.transition(id, &t, &ev).await? {
            Some(s) => s,
            None => return Err(self.why_not(id, action).await),
        };
        self.card(&s, None).await;
        self.detail(s, false).await
    }

    /// Skip review: a submitter holding the kind's publish permission publishes at once. The submission is claimed
    /// first (draft or changes requested -> approved, guarded), so a racing withdraw either wins before anything is
    /// published or credited, or loses with a Conflict (D-618). A failed publish leaves it approved with a
    /// `publish_failed` note; calling this again retries it.
    pub async fn publish_now(&self, c: Caller, id: i64) -> ReviewResult<SubmissionDetail> {
        let s = self.load_own(c.user_id, id).await?;
        let kind = self.kinds.get(&s.kind)?.clone();
        need(c, kind.publish_permission())?;
        machine::next(s.state, Action::PublishNow)?;
        // A reviewer's approval is already final (its items were decided with it): the submitter's retry only
        // re-runs the publish, so it never re-readies, re-syncs or re-approves items the reviewer rejected
        // (SEC-AUD-127, D-624). The direct case still re-runs the item steps below.
        if s.state == SubmissionState::Approved && s.decided_by != Some(c.user_id) {
            if let Err(e) = self.publish_approved(c, s).await {
                tracing::warn!(submission = id, error = %e, "a publish retry failed");
                return Err(e);
            }
            let s = self.load(id).await?;
            return self.detail(s, false).await;
        }
        let items = self.check_ready(&s, kind.as_ref()).await?;
        let mut s = s;
        if s.state != SubmissionState::Approved {
            let ev = self.event(
                "approved",
                c.user_id,
                None,
                false,
                json!({ "direct": true }),
            );
            let t = Transition {
                from: vec![SubmissionState::Draft, SubmissionState::ChangesRequested],
                to: machine::next(s.state, Action::PublishNow)?,
                claim: ClaimPatch::Clear,
                lease: LeaseGuard::None,
                stamp_submitted: true,
                decision: Some((c.user_id, None)),
                stamp_published: false,
                now_ms: self.now(),
            };
            s = match self.repo.transition(id, &t, &ev).await? {
                Some(s) => s,
                None => return Err(self.why_not_claimed(id).await),
            };
        }
        self.sync_items(id, items, true).await?;
        self.repo
            .move_items(id, ItemState::Pending, ItemState::Approved)
            .await?;
        self.repo
            .move_items(id, ItemState::Rejected, ItemState::Approved)
            .await?;
        if let Err(e) = self.publish_approved(c, s).await {
            // The submission stays approved; the submitter retries with publish now.
            tracing::warn!(submission = id, error = %e, "a direct publish failed");
            return Err(e);
        }
        let s = self.load(id).await?;
        self.detail(s, false).await
    }

    /// Why the publish-now claim matched nothing: the state moved under the caller.
    async fn why_not_claimed(&self, id: i64) -> ReviewError {
        match self.repo.get(id).await {
            Ok(Some(s)) if s.state == SubmissionState::Approved => {
                ReviewError::Conflict("this submission is already being published".into())
            }
            Ok(Some(s)) => match machine::next(s.state, Action::PublishNow) {
                Err(e) => e,
                Ok(_) => ReviewError::Conflict("the submission changed; try again".into()),
            },
            Ok(None) => ReviewError::NotFound("submission"),
            Err(e) => e,
        }
    }

    pub async fn withdraw(&self, user: i64, id: i64) -> ReviewResult<SubmissionDetail> {
        let s = self.load_own(user, id).await?;
        let to = machine::next(s.state, Action::Withdraw)?;
        let ev = self.event("withdrawn", user, None, false, json!({}));
        let t = Transition {
            from: machine::sources(Action::Withdraw).to_vec(),
            to,
            claim: ClaimPatch::Clear,
            lease: LeaseGuard::None,
            stamp_submitted: false,
            decision: None,
            stamp_published: false,
            now_ms: self.now(),
        };
        let s = match self.repo.transition(id, &t, &ev).await? {
            Some(s) => s,
            None => return Err(self.why_not(id, Action::Withdraw).await),
        };
        self.card(&s, Some("withdrawn")).await;
        self.detail(s, false).await
    }

    /// The submission when it is the caller's and still with them (draft or changes
    /// requested). Kind specific edit routes call this before touching the content.
    pub async fn editable_mine(&self, user: i64, id: i64) -> ReviewResult<Submission> {
        let s = self.load_own(user, id).await?;
        if machine::editable(s.state) {
            // Every content route of a kind comes through here, and most leave no timeline
            // event: count it as activity so a draft being worked on is not abandoned.
            self.repo.touch(id).await?;
            Ok(s)
        } else {
            Err(ReviewError::Conflict(format!(
                "a {} submission cannot be edited",
                s.state.as_str().replace('_', " ")
            )))
        }
    }

    /// The items registered on a submission. The caller must have authorized the access first
    /// (`own`, `readable_for`, `reviewable`, `editable_mine` or `editable_for`).
    pub async fn items_of(&self, id: i64) -> ReviewResult<Vec<SubmissionItem>> {
        self.repo.items(id).await
    }

    /// The submission when the caller may edit its draft metadata as a reviewer (D-255): it is
    /// `in_review`, the caller holds the kind's review permission, is not the submitter, and holds the
    /// live claim. A claim another reviewer holds is a conflict that names the holder.
    pub async fn editable_reviewer(&self, c: Caller, id: i64) -> ReviewResult<Submission> {
        let (s, _) = self.load_for_review(c, id).await?;
        Self::not_own(c, &s)?;
        if s.state != SubmissionState::InReview {
            return Err(ReviewError::Conflict(format!(
                "a {} submission cannot be edited by a reviewer; claim it first",
                s.state.as_str().replace('_', " ")
            )));
        }
        let live = s.lease_live(self.now());
        match s.claimed_by {
            Some(u) if u == c.user_id && live => Ok(s),
            Some(u) if live => Err(ReviewError::Conflict(format!(
                "the review claim is held by account {u}"
            ))),
            _ => Err(ReviewError::Conflict(
                "you do not hold the review claim on this submission".into(),
            )),
        }
    }

    /// The submission for a draft metadata write by the submitter (draft or changes requested) or by
    /// a reviewer holding the claim, with which of the two it is. A caller who is neither learns
    /// nothing about the submission.
    pub async fn editable_for(&self, c: Caller, id: i64) -> ReviewResult<(Submission, EditAs)> {
        let s = self.load(id).await?;
        if s.submitter_id == Some(c.user_id) {
            return Ok((self.editable_mine(c.user_id, id).await?, EditAs::Submitter));
        }
        let kind = self.kinds.get(&s.kind)?;
        if !c.permissions.has(kind.review_permission()) {
            return Err(ReviewError::NotFound("submission"));
        }
        Ok((self.editable_reviewer(c, id).await?, EditAs::Reviewer))
    }

    /// Post the `metadata_edited` timeline event for a reviewer's write (visible to the submitter).
    pub async fn note_reviewer_edit(
        &self,
        c: Caller,
        id: i64,
        fields: &[&str],
    ) -> ReviewResult<()> {
        let ev = self.event(
            "metadata_edited",
            c.user_id,
            None,
            false,
            json!({ "by": c.user_id.to_string(), "fields": fields }),
        );
        self.repo.add_event(id, &ev).await?;
        Ok(())
    }

    /// Store member artwork (K-11, REV-ED-003) in a slot of the kind (`cover`, `poster`, `backdrop`).
    /// Allowed to whoever may write draft metadata (see [`Self::editable_for`]); a reviewer's write
    /// posts the `metadata_edited` event. Returns the stored image's URL.
    pub async fn set_artwork(
        &self,
        c: Caller,
        id: i64,
        slot: &str,
        image: &[u8],
    ) -> ReviewResult<Option<String>> {
        let (s, who) = self.editable_for(c, id).await?;
        let kind = self.kinds.get(&s.kind)?;
        if !kind.artwork_slots().contains(&slot) {
            return Err(ReviewError::Invalid(format!(
                "a {} submission has no {slot}",
                s.kind
            )));
        }
        let url = kind.set_artwork(&s, c.user_id, slot, image).await?;
        if who == EditAs::Reviewer {
            self.note_reviewer_edit(c, id, &[slot]).await?;
        }
        Ok(url)
    }

    /// Register or relabel an item (a chapter) on behalf of whoever edits: the submitter, or the
    /// reviewer holding the claim.
    pub async fn register_item_for(&self, c: Caller, id: i64, item: NewItem) -> ReviewResult<()> {
        self.editable_for(c, id).await?;
        self.repo.add_item(id, (self.ids)(), &item).await
    }

    pub async fn unregister_item_for(&self, c: Caller, id: i64, ref_id: i64) -> ReviewResult<()> {
        self.editable_for(c, id).await?;
        self.repo.remove_item(id, ref_id).await?;
        Ok(())
    }

    /// The caller's own submission, in any state (for kind specific reads).
    pub async fn own(&self, user: i64, id: i64) -> ReviewResult<Submission> {
        self.load_own(user, id).await
    }

    /// The submission for a kind specific read by its submitter, or by a reviewer of the kind (no claim
    /// needed to look); anyone else learns nothing.
    pub async fn readable_for(&self, c: Caller, id: i64) -> ReviewResult<Submission> {
        let s = self.load(id).await?;
        if s.submitter_id == Some(c.user_id) {
            return Ok(s);
        }
        let kind = self.kinds.get(&s.kind)?;
        if c.permissions.has(kind.review_permission()) && s.submitted_at_ms.is_some() {
            Ok(s)
        } else {
            Err(ReviewError::NotFound("submission"))
        }
    }

    /// The submission when the caller may review its kind (for kind specific reads).
    pub async fn reviewable(&self, c: Caller, id: i64) -> ReviewResult<Submission> {
        Ok(self.load_for_review(c, id).await?.0)
    }

    /// Register an item the submitter added (a chapter). Only while the submission is editable.
    pub async fn register_item(&self, user: i64, id: i64, item: NewItem) -> ReviewResult<()> {
        self.editable_mine(user, id).await?;
        self.repo.add_item(id, (self.ids)(), &item).await
    }

    pub async fn unregister_item(&self, user: i64, id: i64, ref_id: i64) -> ReviewResult<()> {
        self.editable_mine(user, id).await?;
        self.repo.remove_item(id, ref_id).await?;
        Ok(())
    }

    /// The submitter's view: their own submission without internal notes.
    pub async fn get_mine(&self, user: i64, id: i64) -> ReviewResult<SubmissionDetail> {
        let s = self.load_own(user, id).await?;
        self.detail(s, false).await
    }

    pub async fn preview_mine(&self, user: i64, id: i64) -> ReviewResult<Value> {
        let s = self.load_own(user, id).await?;
        let items = self.repo.items(s.id).await?;
        self.kinds.get(&s.kind)?.preview(&s, &items).await
    }

    pub async fn list_mine(
        &self,
        user: i64,
        mut q: SubmissionQuery,
    ) -> ReviewResult<SubmissionPage> {
        q.submitter = Some(user);
        self.page(q, None).await
    }

    async fn page(&self, q: SubmissionQuery, exclude: Option<i64>) -> ReviewResult<SubmissionPage> {
        let (items, total) = self.repo.list(&q, self.now(), exclude).await?;
        Ok(SubmissionPage {
            items,
            total,
            limit: q.limit,
            offset: q.offset,
        })
    }

    /// A note on the timeline. The submitter's notes are public; a reviewer may keep theirs
    /// internal. Final submissions are closed for notes.
    pub async fn comment(
        &self,
        c: Caller,
        id: i64,
        input: CommentInput,
    ) -> ReviewResult<SubmissionDetail> {
        let body = input.body.trim();
        if body.is_empty() || body.chars().count() > MAX_REASON {
            return Err(ReviewError::Invalid(format!(
                "a note must be 1 to {MAX_REASON} characters"
            )));
        }
        let s = self.load(id).await?;
        let own = s.submitter_id == Some(c.user_id);
        let reviewer = if own {
            false
        } else {
            let kind = self.kinds.get(&s.kind)?;
            need(c, kind.review_permission())?;
            true
        };
        if s.state.is_final() {
            return Err(ReviewError::Conflict(format!(
                "a {} submission is closed for notes",
                s.state.as_str()
            )));
        }
        let internal = reviewer && input.internal;
        let ev = self.event(
            "comment",
            c.user_id,
            Some(body.to_owned()),
            internal,
            json!({}),
        );
        self.repo.add_event(id, &ev).await?;
        if reviewer && !internal {
            self.notify(&s, "comment", json!({ "reason": body })).await;
        }
        self.detail(s, reviewer).await
    }

    // ---- reviewer -----------------------------------------------------

    pub async fn get_for_review(&self, c: Caller, id: i64) -> ReviewResult<SubmissionDetail> {
        let (s, _) = self.load_for_review(c, id).await?;
        self.detail(s, true).await
    }

    /// The videos of the items under review (reviewers of the kind).
    pub async fn media_for_review(&self, c: Caller, id: i64) -> ReviewResult<Vec<MediaRef>> {
        let (s, kind) = self.load_for_review(c, id).await?;
        kind.media(&s, &self.repo.items(s.id).await?).await
    }

    pub async fn preview_for_review(&self, c: Caller, id: i64) -> ReviewResult<Value> {
        let (s, kind) = self.load_for_review(c, id).await?;
        kind.preview(&s, &self.repo.items(s.id).await?).await
    }

    /// The review queue: kinds the caller may review, submitted and in review by default,
    /// never the caller's own submissions.
    pub async fn queue(&self, c: Caller, mut q: SubmissionQuery) -> ReviewResult<SubmissionPage> {
        let allowed = self.kinds.reviewable_by(c.permissions);
        if q.kinds.is_empty() {
            q.kinds = allowed;
        } else {
            q.kinds.retain(|k| allowed.contains(k));
        }
        if q.kinds.is_empty() {
            return Ok(SubmissionPage {
                items: Vec::new(),
                total: 0,
                limit: q.limit,
                offset: q.offset,
            });
        }
        if q.states.is_empty() {
            q.states = vec![SubmissionState::Submitted, SubmissionState::InReview];
        }
        // Another member's unsent work is not the reviewer's to read, whatever `state` was asked for: a draft
        // never shows, nor one withdrawn before it was sent (SEC-AUD-034).
        q.submitted_only = true;
        self.page(q, Some(c.user_id)).await
    }

    /// Take the review lease (30 minutes). Taking a lease somebody else still holds needs the
    /// kind's publish permission (`takeover`, curators reassigning work).
    pub async fn claim(
        &self,
        c: Caller,
        id: i64,
        takeover: bool,
    ) -> ReviewResult<SubmissionDetail> {
        let (s, kind) = self.load_for_review(c, id).await?;
        Self::not_own(c, &s)?;
        machine::next(s.state, Action::Claim)?;
        if takeover {
            need(c, kind.publish_permission())?;
        }
        let now = self.now();
        let renewal = s.claimed_by == Some(c.user_id) && s.lease_live(now);
        let ev = (!renewal).then(|| {
            let from = s.claimed_by.filter(|_| s.lease_live(now));
            self.event(
                "claimed",
                c.user_id,
                None,
                false,
                json!({ "took_over_from": from.map(|u| u.to_string()) }),
            )
        });
        let updated = self
            .repo
            .claim(id, c.user_id, now, now + LEASE_MS, takeover, ev.as_ref())
            .await?;
        let Some(updated) = updated else {
            let cur = self.load(id).await?;
            machine::next(cur.state, Action::Claim)?;
            return Err(ReviewError::Conflict(
                "another reviewer holds the claim on this submission".into(),
            ));
        };
        if !renewal {
            self.notify(&updated, "claimed", json!({})).await;
        }
        self.detail(updated, true).await
    }

    /// Give the lease back; the submission returns to the queue.
    pub async fn release(&self, c: Caller, id: i64) -> ReviewResult<SubmissionDetail> {
        let (s, _) = self.load_for_review(c, id).await?;
        let to = machine::next(s.state, Action::Release)?;
        let ev = self.event("released", c.user_id, None, false, json!({}));
        let t = Transition {
            from: machine::sources(Action::Release).to_vec(),
            to,
            claim: ClaimPatch::Clear,
            lease: LeaseGuard::Holder(c.user_id),
            stamp_submitted: false,
            decision: None,
            stamp_published: false,
            now_ms: self.now(),
        };
        match self.repo.transition(id, &t, &ev).await? {
            Some(s) => self.detail(s, true).await,
            None => Err(self.why_not(id, Action::Release).await),
        }
    }

    async fn decide(
        &self,
        c: Caller,
        id: i64,
        action: Action,
        event_kind: &str,
        reason: Option<String>,
    ) -> ReviewResult<Submission> {
        let (s, _) = self.load_for_review(c, id).await?;
        Self::not_own(c, &s)?;
        let to = machine::next(s.state, action)?;
        let ev = self.event(event_kind, c.user_id, reason.clone(), false, json!({}));
        let t = Transition {
            from: machine::sources(action).to_vec(),
            to,
            claim: ClaimPatch::Clear,
            lease: LeaseGuard::Live(c.user_id, self.now()),
            stamp_submitted: false,
            decision: Some((c.user_id, reason.clone())),
            stamp_published: false,
            now_ms: self.now(),
        };
        match self.repo.transition(id, &t, &ev).await? {
            Some(s) => {
                self.notify(&s, event_kind, json!({ "reason": reason }))
                    .await;
                self.card(&s, Some(event_kind)).await;
                Ok(s)
            }
            None => Err(self.why_not(id, action).await),
        }
    }

    /// Send the submission back to the submitter with a note they can see.
    pub async fn request_changes(
        &self,
        c: Caller,
        id: i64,
        input: DecisionInput,
    ) -> ReviewResult<SubmissionDetail> {
        let reason = reason_text(input.reason.as_deref(), true, "requesting changes")?;
        let s = self
            .decide(c, id, Action::RequestChanges, "changes_requested", reason)
            .await?;
        self.detail(s, true).await
    }

    pub async fn reject(
        &self,
        c: Caller,
        id: i64,
        input: DecisionInput,
    ) -> ReviewResult<SubmissionDetail> {
        let reason = reason_text(input.reason.as_deref(), true, "rejecting")?;
        let s = self
            .decide(c, id, Action::Reject, "rejected", reason)
            .await?;
        self.repo
            .move_items(id, ItemState::Pending, ItemState::Rejected)
            .await?;
        self.detail(s, true).await
    }

    /// Approve: pending items become approved (rejected ones stay out), then the kind
    /// publishes. A failing publish leaves the submission approved with a `publish_failed`
    /// note on the timeline; `publish` retries it.
    pub async fn approve(
        &self,
        c: Caller,
        id: i64,
        input: DecisionInput,
    ) -> ReviewResult<SubmissionDetail> {
        let reason = reason_text(input.reason.as_deref(), false, "approving")?;
        let (s0, _) = self.load_for_review(c, id).await?;
        if s0.state == SubmissionState::InReview {
            let items = self.repo.items(id).await?;
            let usable = items
                .iter()
                .any(|i| matches!(i.state, ItemState::Pending | ItemState::Approved));
            if !items.is_empty() && !usable {
                return Err(ReviewError::Conflict(
                    "every item is rejected; reject the submission instead".into(),
                ));
            }
        }
        let s = self
            .decide(c, id, Action::Approve, "approved", reason)
            .await?;
        self.repo
            .move_items(id, ItemState::Pending, ItemState::Approved)
            .await?;
        if let Err(e) = self.publish_approved(c, s).await {
            tracing::warn!(submission = id, error = %e, "publishing an approved submission failed");
        }
        let s = self.load(id).await?;
        self.detail(s, true).await
    }

    /// Publish an approved submission (the retry after a failed publish).
    pub async fn publish(&self, c: Caller, id: i64) -> ReviewResult<SubmissionDetail> {
        let (s, _) = self.load_for_review(c, id).await?;
        machine::next(s.state, Action::Publish)?;
        self.publish_approved(c, s).await?;
        let s = self.load(id).await?;
        self.detail(s, true).await
    }

    async fn approved_items(&self, id: i64) -> ReviewResult<Vec<SubmissionItem>> {
        Ok(self
            .repo
            .items(id)
            .await?
            .into_iter()
            .filter(|i| i.state == ItemState::Approved)
            .collect())
    }

    async fn publish_approved(&self, c: Caller, s: Submission) -> ReviewResult<()> {
        let kind = self.kinds.get(&s.kind)?.clone();
        let approved = self.approved_items(s.id).await?;
        if let Err(e) = kind.publish(&s, &approved).await {
            let msg = e.to_string();
            let ev = self.event("publish_failed", c.user_id, Some(msg), true, json!({}));
            self.repo.add_event(s.id, &ev).await?;
            return Err(e);
        }
        self.repo
            .move_items(s.id, ItemState::Approved, ItemState::Published)
            .await?;
        self.grant_credits(&s, kind.as_ref(), &approved).await;
        let ev = self.event("published", c.user_id, None, false, json!({}));
        let t = Transition {
            from: machine::sources(Action::Publish).to_vec(),
            to: SubmissionState::Published,
            claim: ClaimPatch::Keep,
            lease: LeaseGuard::None,
            stamp_submitted: false,
            decision: None,
            stamp_published: true,
            now_ms: self.now(),
        };
        match self.repo.transition(s.id, &t, &ev).await? {
            Some(done) => {
                // The submitter publishing their own submission directly needs no notice of it.
                if done.submitter_id != Some(c.user_id) {
                    self.notify(&done, "published", json!({})).await;
                }
                self.card(&done, Some("published")).await;
                Ok(())
            }
            None => Err(self.why_not(s.id, Action::Publish).await),
        }
    }

    /// Approve, reject or reset one item while holding the lease.
    pub async fn decide_item(
        &self,
        c: Caller,
        id: i64,
        item: i64,
        input: ItemDecisionInput,
    ) -> ReviewResult<SubmissionDetail> {
        let (s, _) = self.load_for_review(c, id).await?;
        Self::not_own(c, &s)?;
        if s.state != SubmissionState::InReview {
            return Err(ReviewError::Conflict(
                "claim the submission before deciding on items".into(),
            ));
        }
        if s.claimed_by != Some(c.user_id) || !s.lease_live(self.now()) {
            return Err(ReviewError::Conflict(
                "you do not hold the review claim on this submission".into(),
            ));
        }
        if input.state == ItemState::Published {
            return Err(ReviewError::Invalid(
                "an item is published by approving the submission".into(),
            ));
        }
        let note = reason_text(
            input.note.as_deref(),
            input.state == ItemState::Rejected,
            "rejecting an item",
        )?;
        if !self
            .repo
            .set_item_state(id, item, input.state, note.as_deref())
            .await?
        {
            return Err(ReviewError::NotFound("item"));
        }
        let ev = self.event(
            "item_decision",
            c.user_id,
            note,
            false,
            json!({ "item_id": item.to_string(), "state": input.state.as_str() }),
        );
        self.repo.add_event(id, &ev).await?;
        self.detail(s, true).await
    }

    // ---- requests -----------------------------------------------------

    fn section_ok(&self, section: &str) -> ReviewResult<()> {
        match self.kinds.for_section(section) {
            Some(_) => Ok(()),
            None => Err(ReviewError::Invalid(format!("unknown section {section}"))),
        }
    }

    pub async fn create_request(
        &self,
        user: i64,
        section: &str,
        mut input: RequestInput,
    ) -> ReviewResult<ContentRequest> {
        self.section_ok(section)?;
        input.title = input.title.trim().to_owned();
        input.note = input.note.trim().to_owned();
        input.creator = input
            .creator
            .map(|c| c.trim().to_owned())
            .filter(|c| !c.is_empty());
        input.link = input
            .link
            .map(|l| l.trim().to_owned())
            .filter(|l| !l.is_empty());
        if input.title.is_empty() || input.title.chars().count() > 200 {
            return Err(ReviewError::Invalid(
                "the title must be 1 to 200 characters".into(),
            ));
        }
        if input.note.chars().count() > 2000 {
            return Err(ReviewError::Invalid(
                "the note is limited to 2000 characters".into(),
            ));
        }
        if input
            .creator
            .as_deref()
            .is_some_and(|c| c.chars().count() > 200)
        {
            return Err(ReviewError::Invalid(
                "the creator is limited to 200 characters".into(),
            ));
        }
        if input.year.is_some_and(|y| !(1000..=3000).contains(&y)) {
            return Err(ReviewError::Invalid("the year is out of range".into()));
        }
        if let Some(l) = &input.link
            && (l.chars().count() > 500 || !(l.starts_with("https://") || l.starts_with("http://")))
        {
            return Err(ReviewError::Invalid(
                "the link must be an http(s) address of at most 500 characters".into(),
            ));
        }
        if self.repo.open_request_count(user).await? >= MAX_OPEN_REQUESTS {
            return Err(ReviewError::Conflict(format!(
                "you can have {MAX_OPEN_REQUESTS} open requests at a time"
            )));
        }
        self.repo
            .create_request((self.ids)(), section, user, &input)
            .await
    }

    pub async fn list_requests(
        &self,
        viewer: i64,
        mut q: RequestQuery,
    ) -> ReviewResult<RequestPage> {
        self.section_ok(&q.section)?;
        q.limit = q.limit.clamp(1, 100);
        let (items, total) = self.repo.list_requests(&q, viewer).await?;
        Ok(RequestPage {
            items,
            total,
            limit: q.limit,
            offset: q.offset,
        })
    }

    pub async fn vote_request(
        &self,
        user: i64,
        id: i64,
        vote: bool,
    ) -> ReviewResult<ContentRequest> {
        self.repo
            .set_vote(id, user, vote)
            .await?
            .ok_or_else(|| ReviewError::Conflict("the request is unknown or closed".into()))
    }

    /// Link a published submission to an open request and tell everybody who voted. Allowed
    /// to the submitter of that submission and to reviewers of the section.
    pub async fn fulfil_request(
        &self,
        c: Caller,
        id: i64,
        submission: i64,
    ) -> ReviewResult<ContentRequest> {
        let req = self
            .repo
            .get_request(id, c.user_id)
            .await?
            .ok_or(ReviewError::NotFound("request"))?;
        let s = self.load(submission).await?;
        let kind = self.kinds.get(&s.kind)?.clone();
        if kind.section() != Some(req.section.as_str()) {
            return Err(ReviewError::Invalid(
                "the submission belongs to another section".into(),
            ));
        }
        if s.submitter_id != Some(c.user_id) {
            need(c, kind.review_permission())?;
        }
        if s.state != SubmissionState::Published {
            return Err(ReviewError::Conflict(
                "only a published submission can fulfil a request".into(),
            ));
        }
        let done = self
            .repo
            .close_request(id, RequestStatus::Fulfilled, Some(submission), c.user_id)
            .await?
            .ok_or_else(|| ReviewError::Conflict("the request is already closed".into()))?;
        if let Some(ev) = &self.events {
            let voters = self.repo.request_voters(id).await?;
            ev.emit(
                voters,
                json!({
                    "type": "request_fulfilled",
                    "request_id": id.to_string(),
                    "submission_id": submission.to_string(),
                    "title": done.title,
                    "section": done.section,
                    "at_ms": self.now(),
                }),
            )
            .await;
        }
        Ok(done)
    }

    /// Close a request without fulfilling it (reviewers of the section).
    pub async fn decline_request(&self, c: Caller, id: i64) -> ReviewResult<ContentRequest> {
        let req = self
            .repo
            .get_request(id, c.user_id)
            .await?
            .ok_or(ReviewError::NotFound("request"))?;
        let kind = self
            .kinds
            .for_section(&req.section)
            .ok_or(ReviewError::NotFound("request"))?;
        need(c, kind.review_permission())?;
        self.repo
            .close_request(id, RequestStatus::Declined, None, c.user_id)
            .await?
            .ok_or_else(|| ReviewError::Conflict("the request is already closed".into()))
    }

    /// "I'll upload this": say you are working on an open request, with a short note. One
    /// member holds it at a time; claiming again updates the note.
    pub async fn claim_request(
        &self,
        user: i64,
        id: i64,
        input: ClaimRequestInput,
    ) -> ReviewResult<ContentRequest> {
        let note = input.note.trim();
        if note.chars().count() > 500 {
            return Err(ReviewError::Invalid(
                "the note is limited to 500 characters".into(),
            ));
        }
        self.repo
            .claim_request(id, user, note, self.now())
            .await?
            .ok_or_else(|| {
                ReviewError::Conflict(
                    "the request is unknown, closed or somebody else is already on it".into(),
                )
            })
    }

    /// Give a claim up. The holder may; so may reviewers of the section.
    pub async fn release_request(&self, c: Caller, id: i64) -> ReviewResult<ContentRequest> {
        let req = self
            .repo
            .get_request(id, c.user_id)
            .await?
            .ok_or(ReviewError::NotFound("request"))?;
        let force = self
            .kinds
            .for_section(&req.section)
            .is_some_and(|k| c.permissions.has(k.review_permission()));
        self.repo
            .release_request(id, c.user_id, force)
            .await?
            .ok_or_else(|| {
                ReviewError::Conflict("nobody you may release is on this request".into())
            })
    }

    // ---- duplicates (REV-ED-006, REV-RV-003) ---------------------------

    /// The latest resolution on the timeline, if any.
    fn resolution_of(events: &[SubmissionEvent]) -> Option<DuplicateResolution> {
        events
            .iter()
            .rev()
            .find(|e| e.kind == "duplicate_resolved")
            .and_then(|e| serde_json::from_value(e.data.clone()).ok())
    }

    async fn duplicate_report(
        &self,
        s: &Submission,
        kind: &dyn SubmissionKind,
    ) -> ReviewResult<DuplicateReport> {
        let mut matches = kind.duplicates(s).await?;
        matches.sort_by_key(|a| std::cmp::Reverse(a.score));
        matches.truncate(10);
        let events = self.repo.events(s.id).await?;
        Ok(DuplicateReport {
            matches,
            resolution: Self::resolution_of(&events),
        })
    }

    /// Possible duplicates of a submission for its submitter (a warning in the validation
    /// panel; the resolution is the reviewers' business).
    pub async fn duplicates_mine(&self, user: i64, id: i64) -> ReviewResult<DuplicateReport> {
        let s = self.load_own(user, id).await?;
        let kind = self.kinds.get(&s.kind)?.clone();
        let mut r = self.duplicate_report(&s, kind.as_ref()).await?;
        r.resolution = None;
        Ok(r)
    }

    /// Possible duplicates and the reviewers' resolution, for reviewers of the kind.
    pub async fn duplicates_for_review(&self, c: Caller, id: i64) -> ReviewResult<DuplicateReport> {
        let (s, kind) = self.load_for_review(c, id).await?;
        self.duplicate_report(&s, kind.as_ref()).await
    }

    /// Record what the reviewer decided about the duplicates: merge into an existing entry, mark
    /// as a replacement, or not a duplicate. Needs the live claim. A merge or replacement earns
    /// the submitter no contribution credit (spec section 6); the catalog itself is merged with
    /// the section's own merge tool.
    pub async fn resolve_duplicate(
        &self,
        c: Caller,
        id: i64,
        input: DuplicateResolutionInput,
    ) -> ReviewResult<DuplicateReport> {
        let (s, kind) = self.load_for_review(c, id).await?;
        Self::not_own(c, &s)?;
        if s.state != SubmissionState::InReview
            || !s.lease_live(self.now())
            || s.claimed_by != Some(c.user_id)
        {
            return Err(ReviewError::Conflict(
                "claim the submission before resolving its duplicates".into(),
            ));
        }
        let report = self.duplicate_report(&s, kind.as_ref()).await?;
        let target = match input.action {
            DuplicateAction::NotDuplicate => None,
            DuplicateAction::Merge | DuplicateAction::Replacement => {
                let t = input.target.ok_or_else(|| {
                    ReviewError::Invalid("pick the existing entry this refers to".into())
                })?;
                if !report.matches.iter().any(|m| m.ref_id == t) {
                    return Err(ReviewError::Invalid(
                        "the target is not one of the possible duplicates".into(),
                    ));
                }
                Some(t)
            }
        };
        let note = reason_text(input.note.as_deref(), false, "the duplicate note")?;
        let resolution = DuplicateResolution {
            action: input.action,
            target,
            note: note.clone(),
            decided_by: Some(c.user_id),
            decided_at_ms: self.now(),
        };
        let ev = self.event(
            "duplicate_resolved",
            c.user_id,
            note,
            true,
            serde_json::to_value(&resolution).unwrap_or(Value::Null),
        );
        self.repo.add_event(id, &ev).await?;
        Ok(DuplicateReport {
            matches: report.matches,
            resolution: Some(resolution),
        })
    }

    // ---- contribution credits (REV-CORE-006) ---------------------------

    /// Credit the submitter for the new items just published (D-074). Best effort: the
    /// content is already live, so a failure is recorded on the timeline for reviewers and
    /// does not undo the publish.
    async fn grant_credits(
        &self,
        s: &Submission,
        kind: &dyn SubmissionKind,
        published: &[SubmissionItem],
    ) {
        let Some(user) = s.submitter_id else { return };
        // A duplicate merged into an existing entry, or a replacement, earns no credit.
        if let Ok(events) = self.repo.events(s.id).await
            && matches!(
                Self::resolution_of(&events).map(|r| r.action),
                Some(DuplicateAction::Merge | DuplicateAction::Replacement)
            )
        {
            return;
        }
        let section = kind
            .section()
            .unwrap_or_else(|| s.kind.split('.').next().unwrap_or(""));
        let result = async {
            let refs = kind.credit_refs(s, published).await?;
            let credits: Vec<NewCredit> = published
                .iter()
                .filter(|i| refs.contains(&i.ref_id))
                .map(|i| NewCredit {
                    id: (self.ids)(),
                    ref_id: i.ref_id,
                    label: i.label.clone(),
                })
                .collect();
            if credits.is_empty() {
                return Ok(0);
            }
            self.repo.grant_credits(section, user, s.id, &credits).await
        }
        .await;
        match result {
            Ok(_) => {}
            Err(e) => {
                let ev = self.system_event("credit_failed", Some(e.to_string()), true, json!({}));
                let _ = self.repo.add_event(s.id, &ev).await;
            }
        }
    }

    fn system_event(
        &self,
        kind: &str,
        body: Option<String>,
        internal: bool,
        data: Value,
    ) -> NewEvent {
        NewEvent {
            id: (self.ids)(),
            kind: kind.to_owned(),
            actor_id: None,
            body,
            internal,
            data,
        }
    }

    /// The credits earned by a submission (reviewers, or the submitter for their own).
    pub async fn credits(&self, c: Caller, id: i64) -> ReviewResult<Vec<Credit>> {
        let s = self.load(id).await?;
        if s.submitter_id != Some(c.user_id) {
            let kind = self.kinds.get(&s.kind)?;
            need(c, kind.review_permission())?;
        }
        self.repo.credits_for(id).await
    }

    /// Number of live credits of a member.
    pub async fn credit_total(&self, user: i64) -> ReviewResult<i64> {
        self.repo.credit_total(user).await
    }

    /// Unpublishing for cause: revoke the credits of a submission (all, or the listed items).
    /// Needs the kind's publish permission and a reason. The credit rows stay, so publishing
    /// the same item again cannot earn a second credit.
    pub async fn revoke_credits(
        &self,
        c: Caller,
        id: i64,
        refs: Option<Vec<i64>>,
        reason: &str,
    ) -> ReviewResult<u64> {
        let s = self.load(id).await?;
        let kind = self.kinds.get(&s.kind)?.clone();
        need(c, kind.publish_permission())?;
        let reason = reason_text(Some(reason), true, "revoking credits")?.unwrap_or_default();
        let n = self
            .repo
            .revoke_credits(id, refs.as_deref(), &reason, self.now())
            .await?;
        let ev = self.event(
            "credits_revoked",
            c.user_id,
            Some(reason),
            true,
            json!({ "count": n }),
        );
        self.repo.add_event(id, &ev).await?;
        Ok(n)
    }

    // ---- upload allowance (REV-CORE-008) -------------------------------

    fn day_number(&self) -> i64 {
        self.now().div_euclid(DAY_MS)
    }

    /// Reserve `bytes` of the caller's daily upload allowance (50 GB per UTC day). Staff are
    /// exempt (D-082). Called before a presigned upload URL is handed out.
    pub async fn charge_upload(&self, c: Caller, bytes: u64) -> ReviewResult<()> {
        if c.is_staff() {
            return Ok(());
        }
        let Some(limit) = self.daily_limit().await else {
            return Ok(());
        };
        let bytes = i64::try_from(bytes).unwrap_or(i64::MAX);
        match self
            .repo
            .add_upload_bytes(c.user_id, self.day_number(), bytes, limit)
            .await?
        {
            Some(_) => Ok(()),
            None => Err(ReviewError::Conflict(format!(
                "the daily upload limit of {} GB is reached; try again tomorrow (UTC)",
                limit / 1_073_741_824
            ))),
        }
    }

    /// What the caller has left of today's upload allowance.
    pub async fn upload_allowance(&self, c: Caller) -> ReviewResult<UploadAllowance> {
        if c.is_staff() {
            return Ok(UploadAllowance {
                limit_bytes: None,
                used_bytes: 0,
                remaining_bytes: None,
            });
        }
        let used = self.repo.upload_bytes(c.user_id, self.day_number()).await?;
        let limit = self.daily_limit().await;
        Ok(UploadAllowance {
            limit_bytes: limit,
            used_bytes: used,
            remaining_bytes: limit.map(|l| (l - used).max(0)),
        })
    }

    // ---- housekeeping (REV-CORE-009) -----------------------------------

    /// One pass of the housekeeping job: warn members whose draft has been idle for
    /// [`STALE_WARN_DAYS`], abandon drafts idle for [`ABANDON_DAYS`] (only after a warning at
    /// least [`ABANDON_GRACE_DAYS`] old and newer than the draft's last activity), and purge the
    /// content of submissions rejected or withdrawn more than [`PURGE_DAYS`] ago. Every step is
    /// idempotent, so a crashed run is simply repeated.
    pub async fn housekeeping(&self) -> ReviewResult<SweepReport> {
        let now = self.now();
        let mut report = SweepReport::default();
        for s in self
            .repo
            .idle_drafts(now - ABANDON_DAYS * DAY_MS, SWEEP_BATCH)
            .await?
        {
            let warned = self.current_warning(&s).await?;
            match warned {
                Some(w) if now - w >= ABANDON_GRACE_DAYS * DAY_MS => match self.abandon(&s).await {
                    Ok(true) => report.abandoned += 1,
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(submission = s.id, error = %e, "abandoning a stale draft failed");
                        report.failed += 1;
                    }
                },
                Some(_) => {}
                None => {
                    self.warn_stale(&s).await?;
                    report.warned += 1;
                }
            }
        }
        for s in self
            .repo
            .idle_drafts(now - STALE_WARN_DAYS * DAY_MS, SWEEP_BATCH)
            .await?
        {
            if self.current_warning(&s).await?.is_none() {
                self.warn_stale(&s).await?;
                report.warned += 1;
            }
        }
        for s in self
            .repo
            .rejected_unpurged(now - PURGE_DAYS * DAY_MS, SWEEP_BATCH)
            .await?
        {
            match self.purge(&s).await {
                Ok(()) => report.purged += 1,
                Err(e) => {
                    tracing::warn!(submission = s.id, error = %e, "purging a rejected or withdrawn submission failed");
                    report.failed += 1;
                }
            }
        }
        Ok(report)
    }

    /// When the draft was last warned as stale, if nothing has happened on it since: a warning
    /// from before the member came back says nothing about the current idle spell.
    async fn current_warning(&self, s: &Submission) -> ReviewResult<Option<i64>> {
        let Some(warned) = self.repo.last_event_ms(s.id, "stale_warning").await? else {
            return Ok(None);
        };
        let active = self
            .repo
            .events(s.id)
            .await?
            .iter()
            .filter(|e| e.kind != "stale_warning")
            .map(|e| e.created_at_ms)
            .max()
            .unwrap_or(0)
            .max(s.updated_at_ms);
        Ok((warned > active).then_some(warned))
    }

    async fn warn_stale(&self, s: &Submission) -> ReviewResult<()> {
        let at = self.now() + (ABANDON_DAYS - STALE_WARN_DAYS) * DAY_MS;
        let ev = self.system_event("stale_warning", None, false, json!({ "abandon_at_ms": at }));
        self.repo.add_event(s.id, &ev).await?;
        self.notify(s, "stale_warning", json!({ "abandon_at_ms": at }))
            .await;
        Ok(())
    }

    /// Withdraw an abandoned draft and purge its content. `false` when the draft moved on
    /// meanwhile (the guarded write matched nothing).
    async fn abandon(&self, s: &Submission) -> ReviewResult<bool> {
        let ev = self.system_event("abandoned", None, false, json!({}));
        let t = Transition {
            from: vec![SubmissionState::Draft],
            to: SubmissionState::Withdrawn,
            claim: ClaimPatch::Clear,
            lease: LeaseGuard::None,
            stamp_submitted: false,
            decision: None,
            stamp_published: false,
            now_ms: self.now(),
        };
        let Some(done) = self.repo.transition(s.id, &t, &ev).await? else {
            return Ok(false);
        };
        self.notify(&done, "abandoned", json!({})).await;
        self.purge(&done).await?;
        Ok(true)
    }

    async fn purge(&self, s: &Submission) -> ReviewResult<()> {
        let kind = self.kinds.get(&s.kind)?.clone();
        let items = self.repo.items(s.id).await?;
        kind.purge(s, &items).await?;
        let ev = self.system_event("purged", None, true, json!({}));
        self.repo.add_event(s.id, &ev).await?;
        Ok(())
    }
}

fn need(c: Caller, perm: P) -> ReviewResult<()> {
    if c.permissions.has(perm) {
        Ok(())
    } else {
        Err(ReviewError::MissingPermission(perm_name(perm)))
    }
}

fn perm_name(p: P) -> &'static str {
    [
        (P::REVIEW_MEDIA, "REVIEW_MEDIA"),
        (P::REVIEW_READING, "REVIEW_READING"),
        (P::PUBLISH_MEDIA, "PUBLISH_MEDIA"),
        (P::PUBLISH_READING, "PUBLISH_READING"),
        (P::REVIEW_APPS, "REVIEW_APPS"),
        (P::REVIEW_PACKAGES, "REVIEW_PACKAGES"),
    ]
    .into_iter()
    .find(|(b, _)| *b == p)
    .map_or("STAFF_BASIC", |(_, n)| n)
}
