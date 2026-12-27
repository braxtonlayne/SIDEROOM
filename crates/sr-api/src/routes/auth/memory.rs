//! In-memory [`AuthStore`] for tests and local bring-up. One mutex guards all
//! state, so [`AuthStore::register`] is trivially atomic.

use crate::auth::memory::MemorySessions;
use async_trait::async_trait;
use sr_auth::{
    email_token::EmailTokenPurpose,
    invite::InviteCode,
    repo::{SessionRecord, SessionRepository, TotpRecord},
    session::TokenHash,
    store::{
        AccountRecord, AccountState, AuthStore, DeleteRefusal, DeletedAccount, DeviceSighting,
        DiscordLink, EmailChangeApplied, EmailChangeRequest, EmailRevert, EmailRevertOutcome,
        InviteState, PasskeyRecord, RegisterRejection, RegisterTx, Registered, StoreError,
        StoreResult, TrustedDeviceRecord, UndoLinks, held_address, is_held_address,
    },
};
use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard},
};

struct MemInvite {
    issuer_id: i64,
    state: InviteState,
}

struct MemToken {
    user_id: i64,
    purpose: EmailTokenPurpose,
    hash: TokenHash,
    expires_at: i64,
    consumed: bool,
    /// Pending address of a `ChangeEmail` token; remembered old address of a
    /// `RevertEmailChange` token.
    email: Option<String>,
    /// Issue order, shared with two-factor enrolment (the database's `created_at`).
    made: i64,
}

struct MemRecovery {
    id: i64,
    hash: TokenHash,
    used: bool,
}

struct MemTrusted {
    id: i64,
    user_id: i64,
    hash: TokenHash,
    name: Option<String>,
    created_at: i64,
    expires_at: i64,
    revoked: bool,
}

#[derive(Default)]
struct Inner {
    accounts: HashMap<i64, AccountRecord>,
    invites: HashMap<String, MemInvite>,
    /// `(account, delta, reason)`.
    ledger: Vec<(i64, i32, &'static str)>,
    totp: HashMap<i64, TotpRecord>,
    recovery: HashMap<i64, Vec<MemRecovery>>,
    /// When each account's authenticator was confirmed and its recovery codes made.
    totp_made: HashMap<i64, i64>,
    recovery_made: HashMap<i64, i64>,
    tokens: Vec<MemToken>,
    /// Session id to the time of its last second-factor check.
    mfa_verified: HashMap<i64, i64>,
    trusted: Vec<MemTrusted>,
    /// `(actor, action, target, note)`.
    audit: Vec<(i64, String, Option<i64>, String)>,
    /// Discord user id to account id (external identities).
    discord: HashMap<String, i64>,
    /// Discord user ids whose link was removed in settings (the record stays).
    discord_unlinked: HashSet<String>,
    banned_emails: HashSet<String>,
    passkeys: Vec<PasskeyRecord>,
    user_handles: HashMap<i64, Vec<u8>>,
    /// Device keys each account has signed in from (new-device alerts).
    devices: HashMap<i64, HashSet<String>>,
    /// Accounts that turned new-device alerts off.
    login_alerts_off: HashSet<i64>,
    /// Accounts whose first run was re-opened (the in-memory store starts every account as done).
    first_run_open: HashSet<i64>,
    /// Sign-in history as `(account, address, success)`.
    logins: Vec<(i64, Option<IpAddr>, bool)>,
    /// Make `record_login` fail, as an unreachable history table would.
    login_history_down: bool,
    next_row_id: i64,
    /// Lock the Doors and the credit seed (OPS-INV-001).
    controls: sr_auth::store::InviteControls,
}

impl Inner {
    fn next_id(&mut self) -> i64 {
        self.next_row_id += 1;
        self.next_row_id
    }

    /// What a restore removes (D-1110). OAuth grants and tokens are not held here.
    fn remove_sign_in_methods(&mut self, account_id: i64, link_made: i64) {
        self.passkeys.retain(|p| p.account_id != account_id);
        let linked: Vec<String> = self
            .discord
            .iter()
            .filter(|(_, id)| **id == account_id)
            .map(|(d, _)| d.clone())
            .collect();
        self.discord_unlinked.extend(linked);
        let newer = |made: Option<&i64>| made.is_none_or(|m| *m > link_made);
        let unconfirmed = self.totp.get(&account_id).is_some_and(|t| !t.confirmed);
        if unconfirmed || newer(self.totp_made.get(&account_id)) {
            self.totp.remove(&account_id);
        }
        if newer(self.recovery_made.get(&account_id)) {
            self.recovery.remove(&account_id);
        }
    }
}

/// In-memory [`AuthStore`]. Sessions are delegated to a shared
/// [`MemorySessions`] so the `Principal` extractor (which reads
/// `AppState::sessions`) sees sessions created by login.
pub struct MemoryAuthStore {
    inner: Mutex<Inner>,
    sessions: Arc<MemorySessions>,
}

impl MemoryAuthStore {
    /// New empty store sharing `sessions` with the `AppState`.
    pub fn new(sessions: Arc<MemorySessions>) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            sessions,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Insert an account directly (seed/test helper). Grants no credits.
    pub fn add_account(&self, a: AccountRecord) {
        self.lock().accounts.insert(a.id, a);
    }

    /// Insert an open invite issued by `issuer_id`.
    pub fn add_invite(&self, code: &InviteCode, issuer_id: i64) {
        self.lock().invites.insert(
            code.canonical().to_owned(),
            MemInvite {
                issuer_id,
                state: InviteState::Open,
            },
        );
    }

    /// Set the operator's invite controls (test helper, OPS-INV-001).
    pub fn set_invite_controls(&self, controls: sr_auth::store::InviteControls) {
        self.lock().controls = controls;
    }

    /// Mark an invite revoked.
    pub fn revoke_invite(&self, code: &InviteCode) {
        if let Some(i) = self.lock().invites.get_mut(code.canonical()) {
            i.state = InviteState::Revoked;
        }
    }

    /// Add a ledger entry.
    pub fn grant(&self, account: i64, delta: i32, reason: &'static str) {
        self.lock().ledger.push((account, delta, reason));
    }

    /// Credit balance of an account.
    pub fn balance(&self, account: i64) -> i32 {
        self.lock()
            .ledger
            .iter()
            .filter(|(a, ..)| *a == account)
            .map(|(_, d, _)| d)
            .sum()
    }

    /// Ledger entries for an account as `(delta, reason)`.
    pub fn ledger_for(&self, account: i64) -> Vec<(i32, &'static str)> {
        self.lock()
            .ledger
            .iter()
            .filter(|(a, ..)| *a == account)
            .map(|(_, d, r)| (*d, *r))
            .collect()
    }

    /// Treat registrations with this email as belonging to a banned Person.
    pub fn ban_email(&self, email: &str) {
        self.lock().banned_emails.insert(email.to_owned());
    }

    /// Fetch an account (test helper).
    pub fn account(&self, id: i64) -> Option<AccountRecord> {
        self.lock().accounts.get(&id).cloned()
    }

    /// Change an account's state.
    pub fn set_state(&self, id: i64, state: AccountState) {
        if let Some(a) = self.lock().accounts.get_mut(&id) {
            a.state = state;
        }
    }

    /// Sign-in history of `account` as `(address, success)` (test helper).
    pub fn login_events(&self, account: i64) -> Vec<(Option<IpAddr>, bool)> {
        self.lock()
            .logins
            .iter()
            .filter(|(a, _, _)| *a == account)
            .map(|(_, ip, ok)| (*ip, *ok))
            .collect()
    }

    /// Make every later history write fail (test helper).
    pub fn break_login_history(&self) {
        self.lock().login_history_down = true;
    }

    /// Platform audit rows as `(actor, action, target)` (test helper).
    pub fn audit_rows(&self) -> Vec<(i64, String, Option<i64>)> {
        self.lock()
            .audit
            .iter()
            .map(|(a, act, t, _)| (*a, act.clone(), *t))
            .collect()
    }
}

fn infallible<T>(r: Result<T, std::convert::Infallible>) -> StoreResult<T> {
    match r {
        Ok(v) => Ok(v),
        Err(e) => match e {},
    }
}

#[async_trait]
impl AuthStore for MemoryAuthStore {
    async fn invite_state(&self, code: &InviteCode) -> StoreResult<Option<InviteState>> {
        Ok(self.lock().invites.get(code.canonical()).map(|i| i.state))
    }

    async fn note_login_device(
        &self,
        account: i64,
        key: &str,
        _name: &str,
        _now: i64,
    ) -> StoreResult<DeviceSighting> {
        let mut g = self.lock();
        let known = g.devices.entry(account).or_default();
        let had_any = !known.is_empty();
        Ok(if !known.insert(key.to_owned()) {
            DeviceSighting::Known
        } else if had_any {
            DeviceSighting::New
        } else {
            DeviceSighting::First
        })
    }

    async fn login_alerts_enabled(&self, account: i64) -> StoreResult<bool> {
        Ok(!self.lock().login_alerts_off.contains(&account))
    }

    async fn first_run_done(&self, account: i64) -> StoreResult<bool> {
        Ok(!self.lock().first_run_open.contains(&account))
    }

    async fn set_first_run_done(&self, account: i64, done: bool) -> StoreResult<()> {
        let mut g = self.lock();
        if done {
            g.first_run_open.remove(&account);
        } else {
            g.first_run_open.insert(account);
        }
        Ok(())
    }

    async fn set_login_alerts(&self, account: i64, enabled: bool) -> StoreResult<()> {
        let mut g = self.lock();
        if enabled {
            g.login_alerts_off.remove(&account);
        } else {
            g.login_alerts_off.insert(account);
        }
        Ok(())
    }

    async fn invite_credit_balance(&self, account: i64) -> StoreResult<Option<i64>> {
        Ok(Some(
            self.lock()
                .ledger
                .iter()
                .filter(|(a, ..)| *a == account)
                .map(|(_, d, _)| i64::from(*d))
                .sum(),
        ))
    }

    async fn invite_controls(&self) -> StoreResult<sr_auth::store::InviteControls> {
        Ok(self.lock().controls)
    }

    async fn counted_accounts(&self) -> StoreResult<u64> {
        Ok(self
            .lock()
            .accounts
            .values()
            .filter(|a| a.state == AccountState::Active)
            .count() as u64)
    }

    async fn register(&self, tx: RegisterTx) -> StoreResult<Result<Registered, RegisterRejection>> {
        use RegisterRejection::*;
        let mut g = self.lock();
        if g.controls.locked {
            return Ok(Err(Locked));
        }
        let Some(inv) = g.invites.get(tx.code.canonical()) else {
            return Ok(Err(InviteUnavailable));
        };
        if inv.state != InviteState::Open {
            return Ok(Err(InviteUnavailable));
        }
        let issuer_id = inv.issuer_id;
        let active = g
            .accounts
            .values()
            .filter(|a| a.state == AccountState::Active)
            .count() as u64;
        if active >= tx.account_cap {
            return Ok(Err(AtCap));
        }
        let balance: i32 = g
            .ledger
            .iter()
            .filter(|(a, ..)| *a == issuer_id)
            .map(|(_, d, _)| d)
            .sum();
        if balance < 1 {
            return Ok(Err(IssuerOutOfCredits));
        }
        if g.banned_emails.contains(&tx.email) {
            return Ok(Err(PersonBanned));
        }
        if g.accounts.values().any(|a| a.username == tx.username) {
            return Ok(Err(UsernameTaken));
        }
        if g.accounts.values().any(|a| a.email == tx.email) {
            return Ok(Err(EmailTaken));
        }
        if let Some(d) = &tx.discord_id {
            g.discord.entry(d.clone()).or_insert(tx.account_id);
        }
        g.accounts.insert(
            tx.account_id,
            AccountRecord {
                id: tx.account_id,
                person_id: tx.new_person_id,
                username: tx.username,
                display_name: tx.display_name,
                email: tx.email,
                email_verified: false,
                password_hash: tx.password_hash,
                state: AccountState::Active,
                age_confirmed: None,
                age_confirmed_at: None,
                locale: "en-US".into(),
                flags: 0,
            },
        );
        if let Some(i) = g.invites.get_mut(tx.code.canonical()) {
            i.state = InviteState::Redeemed;
        }
        g.ledger.push((issuer_id, -1, "redemption"));
        g.ledger
            .push((tx.account_id, tx.initial_credits, "initial_grant"));
        Ok(Ok(Registered {
            account_id: tx.account_id,
            issuer_id,
        }))
    }

    async fn username_exists(&self, username: &str) -> StoreResult<bool> {
        Ok(self
            .lock()
            .accounts
            .values()
            .any(|a| a.username == username))
    }

    async fn find_by_login(&self, login: &str) -> StoreResult<Option<AccountRecord>> {
        if is_held_address(login) {
            return Ok(None);
        }
        Ok(self
            .lock()
            .accounts
            .values()
            .find(|a| a.username == login || a.email == login)
            .cloned())
    }

    async fn find_by_email(&self, email: &str) -> StoreResult<Option<AccountRecord>> {
        if is_held_address(email) {
            return Ok(None);
        }
        Ok(self
            .lock()
            .accounts
            .values()
            .find(|a| a.email == email)
            .cloned())
    }

    async fn find_by_id(&self, id: i64) -> StoreResult<Option<AccountRecord>> {
        Ok(self.lock().accounts.get(&id).cloned())
    }

    async fn find_by_discord(&self, provider_user_id: &str) -> StoreResult<Option<AccountRecord>> {
        let g = self.lock();
        if g.discord_unlinked.contains(provider_user_id) {
            return Ok(None);
        }
        Ok(g.discord
            .get(provider_user_id)
            .and_then(|id| g.accounts.get(id))
            .cloned())
    }

    async fn discord_linked(&self, account_id: i64) -> StoreResult<bool> {
        let g = self.lock();
        Ok(g.discord
            .iter()
            .any(|(d, id)| *id == account_id && !g.discord_unlinked.contains(d)))
    }

    async fn link_discord(
        &self,
        account_id: i64,
        _identity_id: i64,
        provider_user_id: &str,
        _now: i64,
    ) -> StoreResult<DiscordLink> {
        let mut g = self.lock();
        match g.discord.get(provider_user_id) {
            Some(owner) if *owner != account_id => return Ok(DiscordLink::TakenByOther),
            Some(_) => {
                g.discord_unlinked.remove(provider_user_id);
                g.audit.push((
                    account_id,
                    "auth.discord_link".to_owned(),
                    Some(account_id),
                    String::new(),
                ));
                return Ok(DiscordLink::Linked);
            }
            None => {}
        }
        let has_one = g
            .discord
            .iter()
            .any(|(d, id)| *id == account_id && !g.discord_unlinked.contains(d));
        if has_one {
            return Ok(DiscordLink::AlreadyLinked);
        }
        g.discord.insert(provider_user_id.to_owned(), account_id);
        g.audit.push((
            account_id,
            "auth.discord_link".to_owned(),
            Some(account_id),
            String::new(),
        ));
        Ok(DiscordLink::Linked)
    }

    async fn unlink_discord(&self, account_id: i64, _now: i64) -> StoreResult<bool> {
        let mut g = self.lock();
        let mine: Vec<String> = g
            .discord
            .iter()
            .filter(|(d, id)| **id == account_id && !g.discord_unlinked.contains(*d))
            .map(|(d, _)| d.clone())
            .collect();
        let any = !mine.is_empty();
        g.discord_unlinked.extend(mine);
        if any {
            g.audit.push((
                account_id,
                "auth.discord_unlink".to_owned(),
                Some(account_id),
                String::new(),
            ));
        }
        Ok(any)
    }

    async fn set_password_hash(&self, id: i64, hash: &str) -> StoreResult<()> {
        if let Some(a) = self.lock().accounts.get_mut(&id) {
            hash.clone_into(&mut a.password_hash);
        }
        Ok(())
    }

    async fn mark_email_verified(&self, id: i64) -> StoreResult<()> {
        if let Some(a) = self.lock().accounts.get_mut(&id) {
            a.email_verified = true;
        }
        Ok(())
    }

    async fn set_age_confirmed(&self, id: i64, confirmed: bool, now: i64) -> StoreResult<()> {
        if let Some(a) = self.lock().accounts.get_mut(&id) {
            a.age_confirmed = Some(confirmed);
            a.age_confirmed_at = confirmed.then_some(a.age_confirmed_at.unwrap_or(now));
        }
        Ok(())
    }

    async fn reset_age_confirmed(&self, id: i64) -> StoreResult<()> {
        if let Some(a) = self.lock().accounts.get_mut(&id) {
            a.age_confirmed = None;
            a.age_confirmed_at = None;
        }
        Ok(())
    }

    async fn set_locale(&self, id: i64, locale: &str) -> StoreResult<()> {
        if let Some(a) = self.lock().accounts.get_mut(&id) {
            a.locale = locale.to_owned();
        }
        Ok(())
    }

    async fn set_display_name(&self, id: i64, display_name: Option<&str>) -> StoreResult<()> {
        if let Some(a) = self.lock().accounts.get_mut(&id) {
            a.display_name = display_name.map(str::to_owned);
        }
        Ok(())
    }

    async fn set_username(&self, id: i64, username: &str) -> StoreResult<bool> {
        let mut g = self.lock();
        if g.accounts
            .values()
            .any(|a| a.id != id && a.username == username)
        {
            return Ok(false);
        }
        if let Some(a) = g.accounts.get_mut(&id) {
            username.clone_into(&mut a.username);
        }
        Ok(true)
    }

    async fn email_change_request(&self, req: &EmailChangeRequest<'_>) -> StoreResult<bool> {
        // A test double: the sessions live elsewhere, so this check is outside the lock.
        let sessions = self.list_sessions(req.user_id, 0).await?;
        if !sessions.iter().any(|s| s.id == req.session_id) {
            return Ok(false);
        }
        let mut g = self.lock();
        let current = g.accounts.get(&req.user_id).is_some_and(|a| {
            a.email.eq_ignore_ascii_case(req.old_email) && a.email_verified == req.old_verified
        });
        if !current {
            return Ok(false);
        }
        g.tokens.retain(|t| {
            !(t.user_id == req.user_id
                && t.purpose == EmailTokenPurpose::ChangeEmail
                && !t.consumed)
        });
        let undo_purpose = if req.old_verified {
            EmailTokenPurpose::RevertEmailChange
        } else {
            EmailTokenPurpose::CancelEmailChange
        };
        let made = g.next_id();
        for (purpose, hash, expires_at, email) in [
            (
                EmailTokenPurpose::ChangeEmail,
                req.hash,
                req.expires_at,
                req.new_email,
            ),
            (
                undo_purpose,
                req.undo_hash,
                req.undo_expires_at,
                req.old_email,
            ),
        ] {
            g.tokens.push(MemToken {
                user_id: req.user_id,
                purpose,
                hash,
                expires_at,
                consumed: false,
                email: Some(email.to_owned()),
                made,
            });
        }
        Ok(true)
    }

    async fn email_change_apply(
        &self,
        hash: &TokenHash,
        now: i64,
        undo: &UndoLinks,
    ) -> StoreResult<Option<EmailChangeApplied>> {
        let mut g = self.lock();
        let Some(at) = g.tokens.iter().position(|t| {
            t.purpose == EmailTokenPurpose::ChangeEmail
                && t.hash.ct_eq(hash)
                && !t.consumed
                && t.expires_at > now
        }) else {
            return Ok(None);
        };
        let (account_id, made) = (g.tokens[at].user_id, g.tokens[at].made);
        let Some(new_email) = g.tokens[at].email.clone() else {
            return Ok(None);
        };
        let taken = g
            .accounts
            .values()
            .any(|a| a.id != account_id && a.email.eq_ignore_ascii_case(&new_email));
        let Some(a) = g.accounts.get_mut(&account_id) else {
            return Ok(None);
        };
        let (old_email, old_verified, locale) =
            (a.email.clone(), a.email_verified, a.locale.clone());
        if !taken {
            a.email = new_email;
            a.email_verified = true;
        }
        g.tokens[at].consumed = true;
        if !taken {
            let (purpose, undo_hash) = if old_verified {
                (EmailTokenPurpose::RevertEmailChange, undo.restore)
            } else {
                (EmailTokenPurpose::CancelEmailChange, undo.cancel)
            };
            g.tokens.push(MemToken {
                user_id: account_id,
                purpose,
                hash: undo_hash,
                expires_at: undo.expires_at,
                consumed: false,
                email: Some(old_email.clone()),
                // Dated as the request.
                made,
            });
        }
        Ok(Some(EmailChangeApplied {
            account_id,
            old_email,
            old_verified,
            locale,
            taken,
        }))
    }

    async fn email_change_cancel(&self, user_id: i64) -> StoreResult<bool> {
        let mut g = self.lock();
        let before = g.tokens.len();
        g.tokens.retain(|t| {
            !(t.user_id == user_id && t.purpose == EmailTokenPurpose::ChangeEmail && !t.consumed)
        });
        Ok(g.tokens.len() != before)
    }

    async fn email_revert(&self, hash: &TokenHash, now: i64) -> StoreResult<Option<EmailRevert>> {
        let (account_id, locale, outcome, sign_out) =
            {
                let mut g = self.lock();
                let revert = EmailTokenPurpose::RevertEmailChange;
                // Position in the list is the issue order.
                let Some(at) = g.tokens.iter().position(|t| {
                    t.purpose == revert && t.hash.ct_eq(hash) && !t.consumed && t.expires_at > now
                }) else {
                    return Ok(None);
                };
                let (account_id, made) = (g.tokens[at].user_id, g.tokens[at].made);
                let Some(old) = g.tokens[at].email.clone() else {
                    return Ok(None);
                };
                let Some(account) = g.accounts.get(&account_id).filter(|a| {
                    matches!(a.state, AccountState::Active | AccountState::Deactivated)
                }) else {
                    return Ok(None);
                };
                let (current, locale) = (account.email.clone(), account.locale.clone());
                for (i, t) in g.tokens.iter_mut().enumerate() {
                    if i >= at && t.user_id == account_id && t.purpose == revert {
                        t.consumed = true;
                    }
                }
                let before = g.tokens.len();
                g.tokens.retain(|t| {
                    !(t.user_id == account_id
                        && t.purpose == EmailTokenPurpose::ChangeEmail
                        && !t.consumed)
                });
                let pending = g.tokens.len() != before;
                let unchanged = current.eq_ignore_ascii_case(&old);
                let (outcome, sign_out) = if unchanged && pending {
                    (EmailRevertOutcome::Cancelled, false)
                } else if unchanged {
                    (EmailRevertOutcome::SignedOut, true)
                } else {
                    let taken = g
                        .accounts
                        .values()
                        .any(|a| a.id != account_id && a.email.eq_ignore_ascii_case(&old));
                    let Some(a) = g.accounts.get_mut(&account_id) else {
                        return Err(StoreError("account missing".into()));
                    };
                    a.password_hash = "!".to_owned();
                    if taken {
                        a.email = held_address(account_id);
                    } else {
                        a.email.clone_from(&old);
                    }
                    a.email_verified = !taken;
                    g.remove_sign_in_methods(account_id, made);
                    for t in &mut g.tokens {
                        if t.user_id == account_id
                            && matches!(
                                t.purpose,
                                EmailTokenPurpose::ResetPassword
                                    | EmailTokenPurpose::LoginLink
                                    | EmailTokenPurpose::VerifyEmail
                            )
                        {
                            t.consumed = true;
                        }
                    }
                    if taken {
                        (EmailRevertOutcome::AddressTaken, true)
                    } else {
                        let outcome = EmailRevertOutcome::Restored {
                            removed: current,
                            restored: old,
                        };
                        (outcome, true)
                    }
                };
                (account_id, locale, outcome, sign_out)
            };
        if sign_out {
            self.revoke_sessions_except(account_id, None).await?;
            self.trusted_devices_revoke_all(account_id).await?;
        }
        Ok(Some(EmailRevert {
            account_id,
            locale,
            outcome,
        }))
    }

    async fn record_login(
        &self,
        account_id: i64,
        ip: Option<IpAddr>,
        success: bool,
        _now: i64,
    ) -> StoreResult<()> {
        let mut g = self.lock();
        if g.login_history_down {
            return Err(StoreError("login history unavailable".into()));
        }
        g.logins.push((account_id, ip, success));
        Ok(())
    }

    async fn session_mfa_verified_at(&self, session_id: i64) -> StoreResult<Option<i64>> {
        Ok(self.lock().mfa_verified.get(&session_id).copied())
    }

    async fn session_mark_mfa_verified(&self, session_id: i64, at: i64) -> StoreResult<()> {
        self.lock().mfa_verified.insert(session_id, at);
        Ok(())
    }

    async fn set_email(&self, id: i64, email: &str) -> StoreResult<bool> {
        let mut g = self.lock();
        if g.accounts.values().any(|a| a.id != id && a.email == email) {
            return Ok(false);
        }
        if let Some(a) = g.accounts.get_mut(&id) {
            email.clone_into(&mut a.email);
            a.email_verified = true;
        }
        Ok(true)
    }
    async fn create_session(&self, rec: SessionRecord) -> StoreResult<()> {
        infallible(self.sessions.create(rec).await)
    }

    async fn list_sessions(&self, user_id: i64, now: i64) -> StoreResult<Vec<SessionRecord>> {
        infallible(self.sessions.list_for_user(user_id, now).await)
    }

    async fn revoke_session(&self, user_id: i64, session_id: i64) -> StoreResult<bool> {
        infallible(self.sessions.revoke(user_id, session_id).await)
    }

    async fn revoke_sessions_except(&self, user_id: i64, keep: Option<i64>) -> StoreResult<u64> {
        infallible(self.sessions.revoke_all_except(user_id, keep).await)
    }

    async fn trusted_device_put(
        &self,
        user_id: i64,
        hash: &TokenHash,
        device_name: Option<&str>,
        expires_at: i64,
    ) -> StoreResult<()> {
        let mut g = self.lock();
        let id = g.next_id();
        g.trusted.push(MemTrusted {
            id,
            user_id,
            hash: *hash,
            name: device_name.map(str::to_owned),
            created_at: 0,
            expires_at,
            revoked: false,
        });
        Ok(())
    }

    async fn trusted_device_matches(
        &self,
        user_id: i64,
        hash: &TokenHash,
        now: i64,
    ) -> StoreResult<bool> {
        Ok(self.lock().trusted.iter().any(|t| {
            t.user_id == user_id && !t.revoked && t.expires_at > now && t.hash.ct_eq(hash)
        }))
    }

    async fn trusted_devices_list(
        &self,
        user_id: i64,
        now: i64,
    ) -> StoreResult<Vec<TrustedDeviceRecord>> {
        Ok(self
            .lock()
            .trusted
            .iter()
            .filter(|t| t.user_id == user_id && !t.revoked && t.expires_at > now)
            .map(|t| TrustedDeviceRecord {
                id: t.id,
                device_name: t.name.clone(),
                created_at: t.created_at,
                expires_at: t.expires_at,
            })
            .collect())
    }

    async fn trusted_device_revoke(&self, user_id: i64, id: i64) -> StoreResult<bool> {
        let mut g = self.lock();
        match g
            .trusted
            .iter_mut()
            .find(|t| t.id == id && t.user_id == user_id && !t.revoked)
        {
            Some(t) => {
                t.revoked = true;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn trusted_devices_revoke_all(&self, user_id: i64) -> StoreResult<u64> {
        let mut n = 0;
        for t in self
            .lock()
            .trusted
            .iter_mut()
            .filter(|t| t.user_id == user_id && !t.revoked)
        {
            t.revoked = true;
            n += 1;
        }
        Ok(n)
    }

    async fn totp_get(&self, user_id: i64) -> StoreResult<Option<TotpRecord>> {
        Ok(self.lock().totp.get(&user_id).cloned())
    }

    async fn totp_put_pending(&self, user_id: i64, secret: &[u8]) -> StoreResult<()> {
        self.lock().totp.insert(
            user_id,
            TotpRecord {
                user_id,
                secret: secret.to_vec(),
                confirmed: false,
                last_used_step: None,
            },
        );
        Ok(())
    }

    async fn totp_confirm(&self, user_id: i64, step: u64) -> StoreResult<()> {
        let mut g = self.lock();
        let made = g.next_id();
        g.totp_made.insert(user_id, made);
        if let Some(t) = g.totp.get_mut(&user_id) {
            t.confirmed = true;
            t.last_used_step = Some(step);
        }
        Ok(())
    }

    async fn totp_consume_step(&self, user_id: i64, step: u64) -> StoreResult<bool> {
        let mut g = self.lock();
        let Some(t) = g.totp.get_mut(&user_id) else {
            return Ok(false);
        };
        if sr_auth::totp::step_is_fresh(step, t.last_used_step) {
            t.last_used_step = Some(step);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn totp_delete(&self, user_id: i64) -> StoreResult<()> {
        self.lock().totp.remove(&user_id);
        Ok(())
    }

    async fn recovery_replace_all(&self, user_id: i64, hashes: &[TokenHash]) -> StoreResult<()> {
        let mut g = self.lock();
        let mut rows = Vec::with_capacity(hashes.len());
        for h in hashes {
            rows.push(MemRecovery {
                id: g.next_id(),
                hash: *h,
                used: false,
            });
        }
        g.recovery.insert(user_id, rows);
        let made = g.next_id();
        g.recovery_made.insert(user_id, made);
        Ok(())
    }

    async fn recovery_list_unused(&self, user_id: i64) -> StoreResult<Vec<(i64, TokenHash)>> {
        Ok(self
            .lock()
            .recovery
            .get(&user_id)
            .map(|v| {
                v.iter()
                    .filter(|r| !r.used)
                    .map(|r| (r.id, r.hash))
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn recovery_consume(&self, user_id: i64, row_id: i64, _now: i64) -> StoreResult<bool> {
        let mut g = self.lock();
        let Some(r) = g
            .recovery
            .get_mut(&user_id)
            .and_then(|v| v.iter_mut().find(|r| r.id == row_id))
        else {
            return Ok(false);
        };
        if r.used {
            return Ok(false);
        }
        r.used = true;
        Ok(true)
    }

    async fn email_token_put(
        &self,
        user_id: i64,
        purpose: EmailTokenPurpose,
        hash: &TokenHash,
        expires_at: i64,
    ) -> StoreResult<()> {
        let mut g = self.lock();
        // "This wasn't me" links are never superseded (D-1089).
        if !matches!(
            purpose,
            EmailTokenPurpose::CancelEmailChange | EmailTokenPurpose::RevertEmailChange
        ) {
            g.tokens
                .retain(|t| !(t.user_id == user_id && t.purpose == purpose && !t.consumed));
        }
        g.tokens.push(MemToken {
            user_id,
            purpose,
            hash: *hash,
            expires_at,
            consumed: false,
            email: None,
            made: 0,
        });
        Ok(())
    }

    async fn email_token_consume(
        &self,
        purpose: EmailTokenPurpose,
        hash: &TokenHash,
        now: i64,
    ) -> StoreResult<Option<i64>> {
        let mut g = self.lock();
        let Some(t) = g.tokens.iter_mut().find(|t| {
            t.purpose == purpose && t.hash.ct_eq(hash) && !t.consumed && t.expires_at > now
        }) else {
            return Ok(None);
        };
        t.consumed = true;
        Ok(Some(t.user_id))
    }

    async fn passkey_user_handle(&self, account_id: i64, candidate: &[u8]) -> StoreResult<Vec<u8>> {
        Ok(self
            .lock()
            .user_handles
            .entry(account_id)
            .or_insert_with(|| candidate.to_vec())
            .clone())
    }

    async fn passkey_insert(&self, rec: PasskeyRecord) -> StoreResult<bool> {
        let mut g = self.lock();
        if g.passkeys
            .iter()
            .any(|p| p.credential_id == rec.credential_id)
        {
            return Ok(false);
        }
        g.passkeys.push(rec);
        Ok(true)
    }

    async fn passkey_list(&self, account_id: i64) -> StoreResult<Vec<PasskeyRecord>> {
        Ok(self
            .lock()
            .passkeys
            .iter()
            .filter(|p| p.account_id == account_id)
            .cloned()
            .collect())
    }

    async fn passkey_find(&self, credential_id: &[u8]) -> StoreResult<Option<PasskeyRecord>> {
        Ok(self
            .lock()
            .passkeys
            .iter()
            .find(|p| p.credential_id == credential_id)
            .cloned())
    }

    async fn passkey_rename(&self, account_id: i64, id: i64, name: &str) -> StoreResult<bool> {
        match self
            .lock()
            .passkeys
            .iter_mut()
            .find(|p| p.id == id && p.account_id == account_id)
        {
            Some(p) => {
                name.clone_into(&mut p.name);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn passkey_delete(&self, account_id: i64, id: i64) -> StoreResult<bool> {
        let mut g = self.lock();
        let before = g.passkeys.len();
        g.passkeys
            .retain(|p| !(p.id == id && p.account_id == account_id));
        Ok(g.passkeys.len() != before)
    }

    async fn passkey_record_use(
        &self,
        id: i64,
        expected_sign_count: i64,
        sign_count: i64,
        backup_state: bool,
        now: i64,
    ) -> StoreResult<bool> {
        match self
            .lock()
            .passkeys
            .iter_mut()
            .find(|p| p.id == id && p.sign_count == expected_sign_count)
        {
            Some(p) => {
                p.sign_count = sign_count;
                p.backup_state = backup_state;
                p.last_used_at = Some(now);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn delete_account(
        &self,
        id: i64,
        _ledger_id: i64,
    ) -> StoreResult<Result<DeletedAccount, DeleteRefusal>> {
        {
            let mut g = self.lock();
            let Some(a) = g
                .accounts
                .get_mut(&id)
                .filter(|a| a.state == AccountState::Active)
            else {
                return Ok(Err(DeleteRefusal::NotActive));
            };
            a.state = AccountState::Deleted;
            a.username = format!("deleted.{id}");
            a.display_name = Some("Deleted User".to_owned());
            a.email = format!("deleted.{id}@deleted.invalid");
            a.password_hash = "!".to_owned();
            g.totp.remove(&id);
            g.recovery.remove(&id);
            g.trusted.retain(|t| t.user_id != id);
            g.passkeys.retain(|p| p.account_id != id);
        }
        let _ = self.sessions.revoke_all_except(id, None).await;
        Ok(Ok(DeletedAccount::default()))
    }

    async fn audit(
        &self,
        actor_id: i64,
        action: &str,
        target_id: Option<i64>,
        note: &str,
        _now: i64,
    ) -> StoreResult<()> {
        self.lock()
            .audit
            .push((actor_id, action.to_owned(), target_id, note.to_owned()));
        Ok(())
    }
}
