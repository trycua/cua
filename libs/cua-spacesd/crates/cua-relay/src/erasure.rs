// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keeps an account out of the relay while it is erased, and its credentials
//! from before the erasure out afterwards.
//!
//! Every credential that acts for an account (an account token, a machine
//! token, a pairing code, a share cookie, a machine-minted ticket) is accepted
//! through [`Relay::account_for_token`], [`Relay::machine_for_token`],
//! [`Relay::admit`] or [`Relay::admit_ticket`]. They do two things:
//!
//! - refuse the credential when the account is being erased, or was erased at
//!   or after the time it was issued ([`crate::grants::Grants::erased_since`]);
//! - make the request *hold* the account until its handler is done. A request
//!   that touches someone else's machine holds the machine's owner too
//!   ([`Relay::hold_owner`]), whose audit log it writes to.
//!
//! An erasure ([`Relay::begin_erase`]) refuses new holds, ends the requests
//! that hold the account wherever they wait (a request body can take as long
//! as the client likes), and waits until the last one let go before it touches
//! a store. So no request that was let in before the erasure writes after it.
//!
//! Requests are tracked by [`Erasures::run`], which wraps every route and the
//! proxy.
//! Outside it nothing can be held, and every credential is refused. Work a
//! handler moves to the blocking pool cannot be ended: [`spawn_blocking`] keeps
//! the hold until it is done. Streams outlive their request; the erasure cuts
//! them itself, and mesh connections have their own check when they join
//! ([`crate::mesh`]).
//!
//! A request also writes about accounts it does not act as: whoever a stream
//! is metered as, or the owner of a Space on a removed computer. Their erasure
//! must not end somebody else's request, so it holds them only around the
//! write ([`Erasures::try_hold_sync`]) and leaves the write out when refused.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::auth_log::Reason;
use crate::connector::ConnectorClient;
use crate::directory::MachineRecord;
use crate::grants::TicketInfo;
use crate::oidc::{Identity, OidcValidator, TokenError};
use crate::server::Relay;

/// What the caller of an erased account is told.
pub(crate) const ERASED: &str = "the account was erased";

/// The account is being erased, or was after the credential was issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Erased;

/// Why a request holds an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Holds {
    /// It acts as the account.
    Caller,
    /// It uses a machine of the account.
    Owner,
}

#[derive(Default)]
struct State {
    /// Accounts being erased, with how many erasures of each are running.
    erasing: HashMap<String, usize>,
    /// The requests holding each account, by [`Scope::id`], and what ends
    /// them.
    held: HashMap<String, HashMap<u64, CancellationToken>>,
    /// The addresses found for accounts whose erasure has not finished
    /// ([`Erasures::remember_emails`]).
    #[cfg(feature = "hosted")]
    emails: HashMap<String, Vec<String>>,
}

/// The accounts being erased and the requests that hold accounts. Its lock is
/// a leaf: nothing is called with it held.
#[derive(Default)]
pub(crate) struct Erasures {
    state: Mutex<State>,
    /// Notified when a request lets go of an account being erased.
    released: Notify,
    next: AtomicU64,
}

/// One request and the accounts it holds until it is dropped.
struct Scope {
    erasures: Arc<Erasures>,
    id: u64,
    accounts: Mutex<Vec<String>>,
    /// Cancelled when an account it acts as is erased.
    caller: CancellationToken,
    /// Cancelled when the owner of a machine it uses is erased.
    owner: CancellationToken,
}

impl Drop for Scope {
    fn drop(&mut self) {
        let accounts = std::mem::take(&mut *self.accounts.lock().expect("held accounts"));
        self.erasures.release(self.id, accounts);
    }
}

tokio::task_local! {
    static SCOPE: Arc<Scope>;
}

/// Accounts held around one write ([`Erasures::try_hold_sync`]).
#[must_use = "the accounts are let go once this is dropped"]
pub(crate) struct SyncHold<'a> {
    erasures: &'a Erasures,
    id: u64,
    accounts: Vec<String>,
}

impl Drop for SyncHold<'_> {
    fn drop(&mut self) {
        self.erasures
            .release(self.id, std::mem::take(&mut self.accounts));
    }
}

impl Erasures {
    /// Lets go of what `id` holds, and tells the erasures waiting for it.
    fn release(&self, id: u64, accounts: Vec<String>) {
        if accounts.is_empty() {
            return;
        }
        let mut state = self.state.lock().expect("erasures");
        let mut awaited = false;
        for account in accounts {
            if let Some(requests) = state.held.get_mut(&account) {
                requests.remove(&id);
                if requests.is_empty() {
                    state.held.remove(&account);
                }
            }
            awaited |= state.erasing.contains_key(&account);
        }
        drop(state);
        if awaited {
            self.released.notify_waiters();
        }
    }

    /// Holds `accounts` (empty ids are skipped) until the result is dropped.
    /// `None` while any of them is being erased. Works outside [`Self::run`].
    ///
    /// Nothing ends this hold: an erasure waits for it. Keep it around one
    /// write, never around a wait on a client or the network. Whoever learned
    /// of the account before the hold looks again under it: the account may
    /// have been erased in between.
    pub(crate) fn try_hold_sync(&self, accounts: &[&str]) -> Option<SyncHold<'_>> {
        let mut held: Vec<String> = Vec::with_capacity(accounts.len());
        for account in accounts {
            if !account.is_empty() && !held.iter().any(|h| h == account) {
                held.push((*account).to_owned());
            }
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut state = self.state.lock().expect("erasures");
        if held.iter().any(|a| state.erasing.contains_key(a)) {
            return None;
        }
        for account in &held {
            state
                .held
                .entry(account.clone())
                .or_default()
                .insert(id, CancellationToken::new());
        }
        drop(state);
        Some(SyncHold {
            erasures: self,
            id,
            accounts: held,
        })
    }

    /// Runs `work`, letting it hold accounts. `Err` when one it held began to
    /// be erased: `work` was dropped where it waited, as when a client hangs
    /// up.
    pub(crate) async fn run<T>(
        self: &Arc<Self>,
        work: impl Future<Output = T>,
    ) -> Result<T, Holds> {
        let scope = Arc::new(Scope {
            erasures: self.clone(),
            id: self.next.fetch_add(1, Ordering::Relaxed),
            accounts: Mutex::default(),
            caller: CancellationToken::new(),
            owner: CancellationToken::new(),
        });
        tokio::select! {
            biased;
            _ = scope.caller.cancelled() => Err(Holds::Caller),
            _ = scope.owner.cancelled() => Err(Holds::Owner),
            done = SCOPE.scope(scope.clone(), work) => Ok(done),
        }
    }

    /// Makes the current request hold `accounts` until it is done. Refused
    /// while any of them is being erased, and outside [`Self::run`].
    pub(crate) fn hold(&self, accounts: &[&str], holds: Holds) -> Result<(), Erased> {
        SCOPE
            .try_with(|scope| {
                let mut mine = scope.accounts.lock().expect("held accounts");
                let mut state = self.state.lock().expect("erasures");
                if accounts.iter().any(|a| state.erasing.contains_key(*a)) {
                    return Err(Erased);
                }
                let end = match holds {
                    Holds::Caller => &scope.caller,
                    Holds::Owner => &scope.owner,
                };
                for account in accounts {
                    let requests = state.held.entry((*account).to_owned()).or_default();
                    // Whoever acts as the account is told so, also on its own
                    // machine.
                    if holds == Holds::Caller || !requests.contains_key(&scope.id) {
                        requests.insert(scope.id, end.clone());
                    }
                    if !mine.iter().any(|m| m == account) {
                        mine.push((*account).to_owned());
                    }
                }
                Ok(())
            })
            .unwrap_or(Err(Erased))
    }

    pub(crate) fn is_erasing(&self, account: &str) -> bool {
        self.state
            .lock()
            .expect("erasures")
            .erasing
            .contains_key(account)
    }

    fn begin(self: &Arc<Self>, account: &str) -> EraseGuard {
        let ended: Vec<CancellationToken> = {
            let mut state = self.state.lock().expect("erasures");
            *state.erasing.entry(account.to_owned()).or_default() += 1;
            state
                .held
                .get(account)
                .into_iter()
                .flat_map(|requests| requests.values().cloned())
                .collect()
        };
        for request in ended {
            request.cancel();
        }
        EraseGuard {
            erasures: self.clone(),
            account: account.to_owned(),
        }
    }
}

#[cfg(feature = "hosted")]
impl Erasures {
    /// Keeps the addresses an erasure of `account` found until it finishes
    /// ([`Self::forget_emails`]). The stores that hold them are erased one by
    /// one, so a second try no longer finds them all. Lost with the process.
    pub(crate) fn remember_emails(&self, account: &str, emails: &[String]) {
        let mut state = self.state.lock().expect("erasures");
        state.emails.insert(account.to_owned(), emails.to_vec());
    }

    /// What an unfinished erasure of `account` found.
    pub(crate) fn remembered_emails(&self, account: &str) -> Vec<String> {
        let state = self.state.lock().expect("erasures");
        state.emails.get(account).cloned().unwrap_or_default()
    }

    pub(crate) fn forget_emails(&self, account: &str) {
        self.state.lock().expect("erasures").emails.remove(account);
    }
}

/// Keeps an account out while it is erased ([`Relay::begin_erase`]).
#[must_use = "the account may come back once this is dropped"]
pub struct EraseGuard {
    erasures: Arc<Erasures>,
    account: String,
}

impl EraseGuard {
    /// Waits until no request from before the erasure is left. They were
    /// ended when it began, so this takes as long as the disk work they had
    /// started.
    pub async fn requests_done(&self) {
        loop {
            let released = self.erasures.released.notified();
            tokio::pin!(released);
            // Registered before the look, so a release in between is seen.
            released.as_mut().enable();
            let held = self
                .erasures
                .state
                .lock()
                .expect("erasures")
                .held
                .contains_key(&self.account);
            if !held {
                return;
            }
            released.await;
        }
    }
}

impl Drop for EraseGuard {
    fn drop(&mut self) {
        let mut state = self.erasures.state.lock().expect("erasures");
        if let Some(running) = state.erasing.get_mut(&self.account) {
            *running -= 1;
            if *running == 0 {
                state.erasing.remove(&self.account);
            }
        }
    }
}

/// [`tokio::task::spawn_blocking`] for a request handler: dropping the request
/// does not stop `work`, so the accounts it holds stay held until `work` is
/// done.
pub(crate) fn spawn_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    let scope = SCOPE.try_with(Arc::clone).ok();
    tokio::task::spawn_blocking(move || {
        let _held = scope;
        work()
    })
}

impl Relay {
    /// Keeps `account` out until the guard is dropped: whatever it
    /// authenticates with is refused, and its requests in progress end.
    /// Whoever erases an account holds this from before the first store
    /// changes until the last one has; by then `grants` refuses the
    /// credentials from before.
    pub fn begin_erase(&self, account: &str) -> EraseGuard {
        self.erasures.begin(account)
    }

    /// Whether a credential of `user` in `account`, issued at `issued_at`
    /// (Unix seconds; unknown counts as before), is from before either was
    /// erased.
    pub(crate) fn erased_since(&self, account: &str, user: &str, issued_at: Option<u64>) -> bool {
        [account, user]
            .into_iter()
            .any(|id| self.grants.erased_since(id, issued_at))
    }

    /// Lets the request act as `who`. In this order: an erasure leaves its
    /// mark in `grants` before it lets go of the account.
    pub(crate) fn admit(&self, who: &Identity) -> Result<(), Erased> {
        self.erasures
            .hold(&[&who.account, &who.user], Holds::Caller)?;
        if self.erased_since(&who.account, &who.user, who.issued_at) {
            return Err(Erased);
        }
        Ok(())
    }

    /// Lets the request use a machine-minted ticket. The machine checks the
    /// ticket, so all this trusts it with is naming an account to refuse.
    pub(crate) fn admit_ticket(&self, ticket: &TicketInfo) -> Result<(), Erased> {
        self.erasures.hold(&[&ticket.user], Holds::Caller)?;
        if self.grants.erased_since(&ticket.user, ticket.issued) {
            return Err(Erased);
        }
        Ok(())
    }

    /// The account behind an account token. The only way a request may turn
    /// one into an identity.
    pub(crate) async fn account_for_token(
        &self,
        oidc: &OidcValidator,
        token: &str,
    ) -> Result<Identity, TokenError> {
        let who = oidc.validate(token).await?;
        self.admit(&who)
            .map_err(|Erased| oidc.refusal(token, Reason::AccountErased, ERASED.to_owned()))?;
        Ok(who)
    }

    /// The account and the chat behind the remote gateway's token
    /// ([`crate::connector`]). The only way a request may turn one into them.
    pub(crate) async fn connector_for_token(
        &self,
        oidc: &OidcValidator,
        token: &str,
    ) -> Result<(Identity, ConnectorClient), TokenError> {
        let (who, client) = oidc.validate_connector(token).await?;
        self.admit(&who)
            .map_err(|Erased| oidc.refusal(token, Reason::AccountErased, ERASED.to_owned()))?;
        Ok((who, client))
    }

    /// The machine behind a machine token, which acts for its owner.
    pub(crate) fn machine_for_token(&self, token: &str) -> Option<MachineRecord> {
        let owner = self.directory.machine_for_token(token)?.owner.id;
        self.erasures.hold(&[&owner], Holds::Caller).ok()?;
        // Looked up again: the owner may have been erased before the hold.
        self.directory
            .machine_for_token(token)
            .filter(|r| r.owner.id == owner)
    }

    /// Holds the owner of `record`, whose audit log a request for the machine
    /// writes to. False when the machine is no longer theirs.
    pub(crate) fn hold_owner(&self, record: &MachineRecord) -> bool {
        let owner = &record.owner.id;
        self.erasures.hold(&[owner], Holds::Owner).is_ok()
            && self
                .directory
                .get(&record.id)
                .is_some_and(|now| now.owner.id == *owner)
    }

    /// Machine `id`, its owner held ([`Self::hold_owner`]).
    pub(crate) fn machine_record(&self, id: &str) -> Option<MachineRecord> {
        self.directory.get(id).filter(|r| self.hold_owner(r))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn an_erasure_ends_the_requests_that_hold_the_account_and_no_other() {
        let erasures = Arc::new(Erasures::default());
        let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
        let request = |account: &'static str, holds: Holds| {
            let (erasures, started) = (erasures.clone(), started.clone());
            tokio::spawn(async move {
                let held = erasures.clone();
                erasures
                    .run(async move {
                        held.hold(&[account], holds).unwrap();
                        started.send(()).unwrap();
                        std::future::pending::<()>().await;
                    })
                    .await
            })
        };
        let caller = request("ada", Holds::Caller);
        let owner = request("ada", Holds::Owner);
        let bob = request("bob", Holds::Caller);
        for _ in 0..3 {
            starts.recv().await.unwrap();
        }
        let guard = erasures.begin("ada");
        guard.requests_done().await;
        assert_eq!(caller.await.unwrap(), Err(Holds::Caller));
        assert_eq!(owner.await.unwrap(), Err(Holds::Owner));
        assert!(!bob.is_finished());
        bob.abort();

        // Nobody gets in until the last erasure is done.
        let second = erasures.begin("ada");
        let hold = || erasures.run(async { erasures.hold(&["ada"], Holds::Caller) });
        assert_eq!(hold().await, Ok(Err(Erased)));
        drop(guard);
        assert_eq!(hold().await, Ok(Err(Erased)));
        drop(second);
        assert_eq!(hold().await, Ok(Ok(())));
        let state = erasures.state.lock().unwrap();
        assert!(state.erasing.is_empty());
        assert!(!state.held.contains_key("ada"), "let go when done");
    }

    #[tokio::test]
    async fn blocking_work_keeps_its_hold_after_the_request_ended() {
        let erasures = Arc::new(Erasures::default());
        let (finish, wait) = std::sync::mpsc::channel::<()>();
        let (started, start) = tokio::sync::oneshot::channel();
        let request = tokio::spawn({
            let erasures = erasures.clone();
            async move {
                let held = erasures.clone();
                erasures
                    .run(async move {
                        held.hold(&["ada"], Holds::Caller).unwrap();
                        let work = spawn_blocking(move || wait.recv().unwrap());
                        started.send(()).unwrap();
                        work.await.unwrap();
                    })
                    .await
            }
        });
        start.await.unwrap();
        let guard = erasures.begin("ada");
        assert_eq!(request.await.unwrap(), Err(Holds::Caller));
        let early = tokio::time::timeout(Duration::from_millis(50), guard.requests_done()).await;
        assert!(early.is_err(), "the work still runs");
        finish.send(()).unwrap();
        guard.requests_done().await;
    }

    #[tokio::test]
    async fn an_erasure_waits_for_a_sync_hold_and_refuses_new_ones() {
        let erasures = Arc::new(Erasures::default());
        let first = erasures.try_hold_sync(&["ada", "ada", ""]).unwrap();
        let second = erasures.try_hold_sync(&["bob", "ada"]).unwrap();
        let guard = erasures.begin("ada");
        assert!(erasures.try_hold_sync(&["ada"]).is_none());
        assert!(erasures.try_hold_sync(&["bob", "ada"]).is_none());
        assert!(erasures.try_hold_sync(&["", "bob"]).is_some());

        {
            let done = guard.requests_done();
            tokio::pin!(done);
            assert!(futures_util::poll!(done.as_mut()).is_pending());
            drop(first);
            let still = futures_util::poll!(done.as_mut());
            assert!(still.is_pending(), "the second one holds it");
            drop(second);
            assert!(futures_util::poll!(done.as_mut()).is_ready());
        }
        drop(guard);

        drop(erasures.try_hold_sync(&["ada"]).unwrap());
        let state = erasures.state.lock().unwrap();
        assert!(state.held.is_empty() && state.erasing.is_empty());
    }

    /// The erasure of somebody a request only writes about does not end it.
    #[tokio::test]
    async fn a_sync_hold_does_not_end_the_request_around_it() {
        let erasures = Arc::new(Erasures::default());
        let ran = erasures
            .run(async {
                erasures.hold(&["ada"], Holds::Caller).unwrap();
                let hold = erasures.try_hold_sync(&["bob"]).unwrap();
                let guard = erasures.begin("bob");
                tokio::task::yield_now().await;
                drop(hold);
                guard.requests_done().await;
                "done"
            })
            .await;
        assert_eq!(ran, Ok("done"));
    }

    #[test]
    fn nothing_is_held_outside_a_request() {
        let erasures = Erasures::default();
        assert_eq!(erasures.hold(&["ada"], Holds::Caller), Err(Erased));
    }

    /// A handler that asks the validator or the directory itself would skip
    /// the erasure.
    #[test]
    fn credentials_are_only_accepted_here() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut checked = 0;
        for file in std::fs::read_dir(src).unwrap() {
            let path = file.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            // Where they are defined, and here.
            if !name.ends_with(".rs")
                || ["oidc.rs", "directory.rs", "erasure.rs"].contains(&name.as_str())
            {
                continue;
            }
            checked += 1;
            let text = std::fs::read_to_string(&path).unwrap();
            for (line, code) in text.lines().enumerate() {
                assert!(
                    !code.contains("oidc.validate(")
                        && !code.contains("oidc.validate_connector(")
                        && !code.contains("directory.machine_for_token("),
                    "{name}:{} accepts a credential past the erasure check",
                    line + 1
                );
            }
        }
        assert!(checked > 20);
    }
}
