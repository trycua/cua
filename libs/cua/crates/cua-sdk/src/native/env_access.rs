//! The credential of an env route through `cua daemon`, kept current.
//!
//! The daemon's token for the env of a Space ends when that Space stops, is
//! suspended or is deleted, but a handle here outlives that. So the clients
//! of a handle share one [`EnvToken`], read for each request, and a call the
//! daemon refuses asks for the token of the Space's current run.

use super::run;
use crate::{CuaError, Result};
use cua_spacesd_client::{BearerProvider, ConnectOptions, TransportPreference, error::BoxError};
use futures_util::future::BoxFuture;
use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

/// The token every client of one handle sends; empty for a handle that has
/// none to renew (embedded, or a Space without cua-spacesd).
#[derive(Default)]
pub(crate) struct EnvToken {
    value: Mutex<String>,
    /// Requests that read it.
    sent: AtomicU64,
    renewing: tokio::sync::Mutex<()>,
}

impl EnvToken {
    pub(crate) fn new(token: String) -> Arc<Self> {
        let this = Self::default();
        this.set(token);
        Arc::new(this)
    }

    pub(crate) fn get(&self) -> String {
        self.value.lock().unwrap().clone()
    }

    pub(crate) fn set(&self, token: String) {
        *self.value.lock().unwrap() = token;
    }

    /// What a WebSocket on the route sends.
    pub(crate) fn headers(&self) -> Vec<(String, String)> {
        vec![("authorization".into(), format!("Bearer {}", self.get()))]
    }

    /// Options for a client of the daemon's env route `url`.
    pub(crate) fn connect_options(self: &Arc<Self>, url: &str) -> Result<ConnectOptions> {
        Ok(ConnectOptions::parse(url)?
            .transport(TransportPreference::Native)
            .probe(false)
            // For `SpacesdClient::token` only: the daemon reads the bearer.
            .token(self.get())
            .gateway(self.clone()))
    }
}

impl BearerProvider for EnvToken {
    fn bearer(
        &self,
        _force_refresh: bool,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<String, BoxError>> + Send + '_>> {
        self.sent.fetch_add(1, Ordering::SeqCst);
        let token = self.get();
        Box::pin(async move { Ok(token) })
    }
}

/// A handle whose env token can be asked for again.
pub(crate) trait EnvAccess: Send + Sync {
    fn token(&self) -> &EnvToken;

    /// Asks the daemon for the token and stores it.
    fn ask(&self) -> BoxFuture<'_, Result<()>>;
}

/// Replaces the token `refused`, once for all the calls that found it so;
/// whether there is another one now.
async fn renew(access: &dyn EnvAccess, refused: &str) -> Result<bool> {
    let token = access.token();
    if refused.is_empty() {
        return Ok(false);
    }
    let _one = token.renewing.lock().await;
    if token.get() == refused {
        access.ask().await?;
    }
    Ok(token.get() != refused)
}

fn refused<T>(r: &Result<T>) -> bool {
    matches!(r, Err(CuaError::Unauthenticated(_)))
}

/// Awaits `call`. When it was refused, the next one has the new token.
pub(crate) async fn renewing<T>(
    access: Option<Arc<dyn EnvAccess>>,
    call: impl Future<Output = Result<T>>,
) -> Result<T> {
    let Some(access) = access else {
        return call.await;
    };
    let before = access.token().get();
    let r = call.await;
    if refused(&r)
        && let Err(e) = renew(&*access, &before).await
    {
        tracing::debug!(error = %e, "no new env token");
    }
    r
}

/// [`renewing`] on the SDK runtime.
pub(crate) async fn run_renewing<T: Send + 'static>(
    access: Option<Arc<dyn EnvAccess>>,
    call: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    run(renewing(access, call)).await
}

/// Awaits `call`, and once more with a new token when it was refused before
/// it did anything: its one request was the refused one. A call that got
/// further is not repeated, since a command would run twice.
pub(crate) async fn retrying<T, Fut>(access: &dyn EnvAccess, call: impl Fn() -> Fut) -> Result<T>
where
    Fut: Future<Output = Result<T>>,
{
    let token = access.token();
    let (before, sent) = (token.get(), token.sent.load(Ordering::SeqCst));
    let r = call().await;
    if !refused(&r) {
        return r;
    }
    let nothing_ran = token.sent.load(Ordering::SeqCst) - sent == 1;
    if renew(access, &before).await? && nothing_ran {
        return call().await;
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A route whose token is `t<n>` after `n` renewals.
    #[derive(Default)]
    struct Route {
        token: EnvToken,
        asked: AtomicU64,
    }

    impl EnvAccess for Route {
        fn token(&self) -> &EnvToken {
            &self.token
        }

        fn ask(&self) -> BoxFuture<'_, Result<()>> {
            let n = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
            self.token.set(format!("t{n}"));
            Box::pin(async { Ok(()) })
        }
    }

    impl Route {
        fn at(token: &str) -> Self {
            let route = Self::default();
            route.token.set(token.into());
            route
        }

        /// One request, accepted only with `good`.
        async fn request(&self, good: &str) -> Result<()> {
            match self.token.bearer(false).await.unwrap() == good {
                true => Ok(()),
                false => Err(CuaError::Unauthenticated("refused".into())),
            }
        }
    }

    #[tokio::test]
    async fn a_call_refused_at_its_first_request_is_made_again() {
        let route = Route::at("old");
        retrying(&route, || route.request("t1")).await.unwrap();
        assert_eq!(route.asked.load(Ordering::SeqCst), 1);
        retrying(&route, || route.request("t1")).await.unwrap();
        assert_eq!(route.asked.load(Ordering::SeqCst), 1, "no renewal");
    }

    #[tokio::test]
    async fn a_call_refused_later_is_not_repeated() {
        let route = Route::at("old");
        let runs = AtomicU64::new(0);
        let call = || async {
            runs.fetch_add(1, Ordering::SeqCst);
            route.request("old").await?;
            route.request("t1").await
        };
        assert!(refused(&retrying(&route, call).await));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(route.token.get(), "t1", "the next call has the new token");
    }

    #[tokio::test]
    async fn calls_refused_together_renew_once() {
        let route = Route::at("old");
        let (a, b) = tokio::join!(renew(&route, "old"), renew(&route, "old"));
        assert!(a.unwrap() && b.unwrap());
        assert_eq!(route.asked.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_handle_without_a_token_asks_for_none() {
        let route = Route::default();
        assert!(refused(&retrying(&route, || route.request("x")).await));
        assert_eq!(route.asked.load(Ordering::SeqCst), 0);
    }
}
