// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The registry and a provider together.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future as _;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use serde::Serialize;

use crate::event::{Payload, PushEvent};
use crate::provider::{ProviderError, PushProvider};
use crate::registry::{Registration, Registry, RegistryError};

/// Events remembered to send each once to a phone.
const SEEN_MAX: usize = 2048;

/// What became of one event.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Delivery {
    /// Phones the alert was handed to.
    pub sent: usize,
    /// Phones whose token the provider said is gone (their registration
    /// was removed).
    pub dropped: usize,
    /// Phones the provider could not reach now.
    pub failed: usize,
    /// Why nothing was sent, when nothing was: `duplicate`,
    /// `preferences_off`, `no_phones`, `not_configured`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<&'static str>,
}

/// The events sent lately, as `(account, event id)`: in order, and for each
/// the ids of the phones that got it or are being sent it now.
#[derive(Default)]
struct Seen {
    order: VecDeque<(String, String)>,
    phones: HashMap<(String, String), HashSet<String>>,
}

pub struct PushHub {
    pub registry: Registry,
    provider: Arc<dyn PushProvider>,
    seen: Mutex<Seen>,
}

impl PushHub {
    pub fn new(registry: Registry, provider: Arc<dyn PushProvider>) -> PushHub {
        PushHub {
            registry,
            provider,
            seen: Mutex::default(),
        }
    }

    pub fn provider_name(&self) -> &'static str {
        self.provider.name()
    }

    /// Claims the send of `(account, id)` to `phone`; `None` when it got the
    /// event already, or another call is sending it now.
    fn claim<'a>(&'a self, account: &str, id: &str, phone: &'a str) -> Option<Claim<'a>> {
        let key = (account.to_string(), id.to_string());
        let mut seen = self.seen.lock().expect("push seen");
        let seen = &mut *seen;
        let phones = seen.phones.entry(key.clone()).or_insert_with(|| {
            seen.order.push_back(key.clone());
            HashSet::new()
        });
        if !phones.insert(phone.to_string()) {
            return None;
        }
        while seen.order.len() > SEEN_MAX {
            if let Some(old) = seen.order.pop_front() {
                seen.phones.remove(&old);
            }
        }
        Some(Claim {
            hub: self,
            key,
            phone,
            sent: false,
        })
    }

    /// Sends `event` to the phones of `account` that want it and have not got
    /// it, all at the same time: one the provider is slow for does not hold
    /// up the others. A phone that did not get it, also because the caller
    /// stopped waiting, gets it when the event is reported again.
    pub async fn notify(&self, account: &str, event: &PushEvent) -> Delivery {
        if !self.registry.preferences(account).wants(event.kind) {
            return Delivery {
                skipped: Some("preferences_off"),
                ..Default::default()
            };
        }
        let phones: Vec<_> = self
            .registry
            .phones(account)
            .into_iter()
            .filter(|p| self.provider.serves(p) && p.takes(event.kind))
            .collect();
        if phones.is_empty() {
            return Delivery {
                skipped: Some("no_phones"),
                ..Default::default()
            };
        }
        let payload = event.payload();
        let mut sends: Vec<_> = phones
            .iter()
            .filter_map(|phone| {
                let claim = self.claim(account, &event.id, &phone.id)?;
                Some(Box::pin(self.send_one(account, phone, &payload, claim)))
            })
            .collect();
        if sends.is_empty() {
            return Delivery {
                skipped: Some("duplicate"),
                ..Default::default()
            };
        }
        let mut out = Delivery::default();
        let mut not_configured = false;
        std::future::poll_fn(|cx| {
            sends.retain_mut(|send| {
                let Poll::Ready(result) = send.as_mut().poll(cx) else {
                    return true;
                };
                match result {
                    Sent::Yes => out.sent += 1,
                    Sent::Dropped => out.dropped += 1,
                    Sent::AlreadyGone => {}
                    Sent::NotConfigured => not_configured = true,
                    Sent::Failed => out.failed += 1,
                }
                false
            });
            if sends.is_empty() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        if out.sent == 0 && not_configured {
            out.skipped = Some("not_configured");
        }
        out
    }

    async fn send_one(
        &self,
        account: &str,
        phone: &Registration,
        payload: &Payload,
        mut claim: Claim<'_>,
    ) -> Sent {
        match self.provider.send(phone, payload).await {
            Ok(()) => {
                claim.sent = true;
                Sent::Yes
            }
            Err(ProviderError::InvalidToken) => {
                if self
                    .registry
                    .unregister_unchanged(account, phone)
                    .unwrap_or(false)
                {
                    Sent::Dropped
                } else {
                    Sent::AlreadyGone
                }
            }
            Err(ProviderError::NotConfigured) => Sent::NotConfigured,
            Err(e) => {
                tracing::warn!(provider = self.provider.name(), error = %e, "push not sent");
                Sent::Failed
            }
        }
    }
}

/// What became of one phone's alert.
enum Sent {
    Yes,
    /// Its token is dead and its registration was removed.
    Dropped,
    /// Its token is dead and its registration was gone, or replaced, already.
    AlreadyGone,
    NotConfigured,
    Failed,
}

/// One phone's send of an event. Dropped before it was sent, also when the
/// send was cancelled, the phone may be tried again.
struct Claim<'a> {
    hub: &'a PushHub,
    key: (String, String),
    phone: &'a str,
    sent: bool,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        if self.sent {
            return;
        }
        let mut seen = self.hub.seen.lock().expect("push seen");
        let Some(phones) = seen.phones.get_mut(&self.key) else {
            return;
        };
        phones.remove(self.phone);
        if phones.is_empty() {
            seen.phones.remove(&self.key);
            seen.order.retain(|k| *k != self.key);
        }
    }
}

/// A registry error as a short code for the wire.
pub fn error_code(e: &RegistryError) -> &'static str {
    match e {
        RegistryError::Invalid(_) => "invalid",
        RegistryError::Limit(_) => "limit",
        RegistryError::NotFound => "not_found",
        RegistryError::Storage(_) => "storage",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::EventKind;
    use crate::provider::{MockProvider, NoProvider};
    use crate::registry::{Platform, PreferencesPatch};

    fn ev(id: &str, kind: EventKind) -> PushEvent {
        PushEvent {
            id: id.into(),
            kind,
            space: Some("relay:abc".into()),
            entry: Some(3),
            agent: Some("Claude Code".into()),
            scope_choices: vec![],
            at_ms: 0,
        }
    }

    fn tok(n: u8) -> String {
        format!("{:02x}", n).repeat(32)
    }

    fn add(h: &PushHub, acct: &str, n: u8) {
        h.registry
            .register(
                acct,
                &format!("dev_{n:08}"),
                Platform::Ios,
                &tok(n),
                "app",
                false,
                "",
                None,
                "en",
                true,
            )
            .unwrap();
    }

    fn hub(mock: &Arc<MockProvider>) -> PushHub {
        PushHub::new(Registry::in_memory(), mock.clone())
    }

    #[tokio::test]
    async fn an_event_reaches_each_phone_once() {
        let mock = Arc::new(MockProvider::new());
        let h = hub(&mock);
        add(&h, "a", 1);
        add(&h, "a", 2);
        let d = h.notify("a", &ev("n1", EventKind::ApprovalNeeded)).await;
        assert_eq!(d.sent, 2);
        let again = h.notify("a", &ev("n1", EventKind::ApprovalNeeded)).await;
        assert_eq!((again.sent, again.skipped), (0, Some("duplicate")));
        assert_eq!(mock.sent().len(), 2);
        assert_eq!(mock.sent()[0].1.title, "Claude Code needs you");
    }

    /// A phone corrects its registration (here: the sandbox flag) while an
    /// alert to the old one is on its way.
    #[tokio::test]
    async fn a_dead_send_does_not_drop_a_registration_made_since() {
        struct Corrected(std::sync::Weak<PushHub>);
        #[async_trait::async_trait]
        impl PushProvider for Corrected {
            fn name(&self) -> &'static str {
                "corrected"
            }
            fn serves(&self, _: &Registration) -> bool {
                true
            }
            async fn send(&self, reg: &Registration, _: &Payload) -> Result<(), ProviderError> {
                if reg.sandbox {
                    return Ok(());
                }
                let hub = self.0.upgrade().unwrap();
                hub.registry
                    .register(
                        "a",
                        &reg.id,
                        Platform::Ios,
                        &reg.token,
                        "app",
                        true,
                        "",
                        None,
                        "en",
                        true,
                    )
                    .unwrap();
                Err(ProviderError::InvalidToken)
            }
        }
        let h = Arc::new_cyclic(|hub| {
            PushHub::new(Registry::in_memory(), Arc::new(Corrected(hub.clone())))
        });
        add(&h, "a", 1);
        let d = h.notify("a", &ev("n1", EventKind::TaskFailed)).await;
        assert_eq!((d.sent, d.dropped), (0, 0));
        assert_eq!(h.registry.phones("a").len(), 1, "the phone is forgotten");
        let d = h.notify("a", &ev("n2", EventKind::TaskFailed)).await;
        assert_eq!(d.sent, 1);
    }

    #[tokio::test]
    async fn another_account_gets_nothing() {
        let mock = Arc::new(MockProvider::new());
        let h = hub(&mock);
        add(&h, "a", 1);
        let d = h.notify("b", &ev("n1", EventKind::TaskFailed)).await;
        assert_eq!(d.skipped, Some("no_phones"));
        assert!(mock.sent().is_empty());
    }

    #[tokio::test]
    async fn preferences_turn_kinds_and_everything_off() {
        let mock = Arc::new(MockProvider::new());
        let h = hub(&mock);
        add(&h, "a", 1);
        h.registry
            .set_preferences(
                "a",
                &PreferencesPatch {
                    task_finished: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            h.notify("a", &ev("n1", EventKind::TaskFinished))
                .await
                .skipped,
            Some("preferences_off")
        );
        assert_eq!(
            h.notify("a", &ev("n2", EventKind::TaskFailed)).await.sent,
            1
        );
        h.registry
            .set_preferences(
                "a",
                &PreferencesPatch {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            h.notify("a", &ev("n3", EventKind::ApprovalNeeded))
                .await
                .skipped,
            Some("preferences_off")
        );
        assert_eq!(mock.sent().len(), 1);
    }

    #[tokio::test]
    async fn a_dead_token_is_dropped_and_a_busy_provider_can_be_retried() {
        let mock = Arc::new(MockProvider::new());
        let h = hub(&mock);
        add(&h, "a", 1);
        add(&h, "a", 2);
        mock.fail_token(&tok(1), ProviderError::InvalidToken);
        let d = h.notify("a", &ev("n1", EventKind::AgentBlocked)).await;
        assert_eq!((d.sent, d.dropped), (1, 1));
        assert_eq!(h.registry.phones("a").len(), 1);

        let mock = Arc::new(MockProvider::new());
        let h = hub(&mock);
        add(&h, "a", 5);
        mock.fail_token(&tok(5), ProviderError::Transient("503".into()));
        let d = h.notify("a", &ev("n1", EventKind::TaskFailed)).await;
        assert_eq!((d.sent, d.failed), (0, 1));
        // The same event is tried again when the daemon reports it again.
        let d = h.notify("a", &ev("n1", EventKind::TaskFailed)).await;
        assert_eq!(d.failed, 1);
        assert_ne!(d.skipped, Some("duplicate"));
    }

    /// Never answers the first send.
    #[derive(Default)]
    struct HangsOnce(std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl PushProvider for HangsOnce {
        fn name(&self) -> &'static str {
            "hangs"
        }
        fn serves(&self, _: &crate::registry::Registration) -> bool {
            true
        }
        async fn send(
            &self,
            _: &crate::registry::Registration,
            _: &crate::event::Payload,
        ) -> Result<(), ProviderError> {
            if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn an_event_whose_send_was_cancelled_can_be_sent_again() {
        let h = PushHub::new(Registry::in_memory(), Arc::new(HangsOnce::default()));
        add(&h, "a", 1);
        let e = ev("n1", EventKind::ApprovalNeeded);
        let cancelled =
            tokio::time::timeout(std::time::Duration::from_millis(50), h.notify("a", &e)).await;
        assert!(cancelled.is_err());
        let again = h.notify("a", &e).await;
        assert_eq!((again.sent, again.skipped), (1, None));
        // Once somebody got it, it is a duplicate.
        assert_eq!(h.notify("a", &e).await.skipped, Some("duplicate"));
    }

    /// Never answers for one token, and keeps the tokens it sent to.
    struct HangsFor {
        token: String,
        sent: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl PushProvider for HangsFor {
        fn name(&self) -> &'static str {
            "hangs-for"
        }
        fn serves(&self, _: &Registration) -> bool {
            true
        }
        async fn send(&self, reg: &Registration, _: &Payload) -> Result<(), ProviderError> {
            if reg.token == self.token {
                std::future::pending::<()>().await;
            }
            self.sent.lock().unwrap().push(reg.token.clone());
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_phone_the_provider_hangs_for_does_not_hold_up_the_others() {
        let provider = Arc::new(HangsFor {
            token: tok(1),
            sent: Mutex::default(),
        });
        let h = PushHub::new(Registry::in_memory(), provider.clone());
        for n in 1..=3 {
            add(&h, "a", n);
        }
        let e = ev("n1", EventKind::ApprovalNeeded);
        for _ in 0..2 {
            let waited =
                tokio::time::timeout(std::time::Duration::from_millis(50), h.notify("a", &e)).await;
            assert!(waited.is_err());
            // Reported again, only the phone that has not got it is tried.
            assert_eq!(*provider.sent.lock().unwrap(), [tok(2), tok(3)]);
        }
    }

    #[tokio::test]
    async fn a_phone_that_missed_an_event_gets_it_when_it_is_reported_again() {
        /// Busy for one token until told otherwise.
        struct BusyFor(String, std::sync::atomic::AtomicBool, MockProvider);
        #[async_trait::async_trait]
        impl PushProvider for BusyFor {
            fn name(&self) -> &'static str {
                "busy"
            }
            fn serves(&self, _: &Registration) -> bool {
                true
            }
            async fn send(&self, reg: &Registration, p: &Payload) -> Result<(), ProviderError> {
                if reg.token == self.0 && self.1.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(ProviderError::Transient("503".into()));
                }
                self.2.send(reg, p).await
            }
        }
        let provider = Arc::new(BusyFor(tok(2), true.into(), MockProvider::new()));
        let h = PushHub::new(Registry::in_memory(), provider.clone());
        add(&h, "a", 1);
        add(&h, "a", 2);
        let e = ev("n1", EventKind::ApprovalNeeded);
        let d = h.notify("a", &e).await;
        assert_eq!((d.sent, d.failed), (1, 1));
        provider.1.store(false, std::sync::atomic::Ordering::SeqCst);
        let d = h.notify("a", &e).await;
        assert_eq!((d.sent, d.failed, d.skipped), (1, 0, None));
        let got: Vec<_> = provider.2.sent().into_iter().map(|s| s.0.token).collect();
        assert_eq!(got, [tok(1), tok(2)], "each phone once");
        assert_eq!(h.notify("a", &e).await.skipped, Some("duplicate"));
    }

    #[tokio::test]
    async fn without_a_provider_registrations_are_kept_and_the_event_says_so() {
        let h = PushHub::new(Registry::in_memory(), Arc::new(NoProvider));
        add(&h, "a", 1);
        let d = h.notify("a", &ev("n1", EventKind::TaskFinished)).await;
        assert_eq!(d.skipped, Some("not_configured"));
        assert_eq!(h.registry.phones("a").len(), 1);
        assert_eq!(h.provider_name(), "none");
    }
}
