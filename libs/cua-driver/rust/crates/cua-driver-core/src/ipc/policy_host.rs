// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The host's [`HostPolicyHook`] over the daemon socket.
//!
//! An app that runs the driver as a child process implements the same trait as
//! an in-process host and passes it to [`attach`]. The daemon only accepts the
//! process that embeds it, and asks it about every action:
//!
//! ```text
//! daemon → {"decide":{"id":1,"action":{"verb":"click","pid":42,…}}}
//! host   → {"decide":{"id":1,"decision":{"decision":"require_confirmation","reason":"Send mail"}}}
//! daemon → {"confirm":{"id":2,"action":{…},"reason":"Send mail"}}
//! host   → {"confirm":{"id":2,"confirmed":true}}
//! daemon → {"cancel":{"id":2}}          the caller gave up, close the prompt
//! ```
//!
//! Once a host has attached, actions are refused whenever it is gone.

use super::{
    lanes::{send, Lines, MAX_REPLY},
    ConnectPolicy, LocalIpcStream,
};
use crate::{
    daemon::{DaemonRequest, DaemonResponse},
    policy::{HostAction, HostDecision, HostPolicyHook},
};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufRead, AsyncWrite, BufReader},
    sync::{mpsc, oneshot},
};

/// The daemon method that turns a connection into the host's policy channel.
pub const METHOD: &str = "policy_host";

/// A rule check is code. A person answering a prompt takes longer.
const DECIDE_LIMIT: Duration = Duration::from_secs(10);
const CONFIRM_LIMIT: Duration = Duration::from_secs(120);

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Ask {
    Decide {
        id: u64,
        action: HostAction,
    },
    Confirm {
        id: u64,
        action: HostAction,
        reason: String,
    },
    Cancel {
        id: u64,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Answer {
    Decide { id: u64, decision: HostDecision },
    Confirm { id: u64, confirmed: bool },
}

impl Answer {
    fn id(&self) -> u64 {
        match self {
            Self::Decide { id, .. } | Self::Confirm { id, .. } => *id,
        }
    }
}

/// The daemon's end: a hook that asks whichever host is attached.
pub struct Bridge {
    required: bool,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// A host attached at some point, so its absence now means no.
    claimed: bool,
    asks: Option<mpsc::UnboundedSender<Ask>>,
    waiting: HashMap<u64, oneshot::Sender<Answer>>,
    last_id: u64,
}

/// Withdraws a question when its action is dropped.
struct Question<'a> {
    bridge: &'a Bridge,
    id: u64,
}

impl Drop for Question<'_> {
    fn drop(&mut self) {
        let mut state = self.bridge.state.lock().unwrap();
        if state.waiting.remove(&self.id).is_some() {
            if let Some(asks) = &state.asks {
                let _ = asks.send(Ask::Cancel { id: self.id });
            }
        }
    }
}

impl Bridge {
    /// With `required`, nothing runs before a host attaches.
    pub fn new(required: bool) -> Arc<Self> {
        Arc::new(Self {
            required,
            state: Mutex::default(),
        })
    }

    /// Take the single host slot. Dropping the seat frees it.
    pub fn claim(self: &Arc<Self>) -> Result<Seat, String> {
        let mut state = self.state.lock().unwrap();
        if state.asks.is_some() {
            return Err("a policy host is already attached".into());
        }
        let (asks, outgoing) = mpsc::unbounded_channel();
        state.claimed = true;
        state.asks = Some(asks);
        Ok(Seat {
            bridge: self.clone(),
            outgoing,
        })
    }

    pub fn is_attached(&self) -> bool {
        self.state.lock().unwrap().asks.is_some()
    }

    async fn ask(&self, limit: Duration, question: impl FnOnce(u64) -> Ask) -> Option<Answer> {
        let (reply, answer) = oneshot::channel();
        let question = {
            let mut state = self.state.lock().unwrap();
            state.last_id += 1;
            let id = state.last_id;
            state.asks.as_ref()?.send(question(id)).ok()?;
            state.waiting.insert(id, reply);
            Question { bridge: self, id }
        };
        let answer = tokio::time::timeout(limit, answer).await;
        drop(question);
        answer.ok()?.ok()
    }
}

#[async_trait]
impl HostPolicyHook for Bridge {
    async fn decide(&self, action: &HostAction) -> HostDecision {
        if !self.required && !self.state.lock().unwrap().claimed {
            return HostDecision::Allow;
        }
        let action = action.clone();
        let answer = self.ask(DECIDE_LIMIT, |id| Ask::Decide { id, action });
        match answer.await {
            Some(Answer::Decide { decision, .. }) => decision,
            _ => HostDecision::Deny {
                reason: "The host app that decides about input is not answering".into(),
            },
        }
    }

    async fn confirm(&self, action: &HostAction, reason: &str) -> bool {
        let (action, reason) = (action.clone(), reason.to_owned());
        let answer = self.ask(CONFIRM_LIMIT, |id| Ask::Confirm { id, action, reason });
        matches!(
            answer.await,
            Some(Answer::Confirm {
                confirmed: true,
                ..
            })
        )
    }
}

/// One attached host connection.
pub struct Seat {
    bridge: Arc<Bridge>,
    outgoing: mpsc::UnboundedReceiver<Ask>,
}

impl Seat {
    /// Carry questions and answers until the host disconnects.
    pub async fn serve(
        mut self,
        reader: impl AsyncBufRead + Unpin,
        mut writer: impl AsyncWrite + Unpin,
    ) -> Result<()> {
        let mut lines = Lines::new(reader, MAX_REPLY);
        loop {
            tokio::select! {
                Some(ask) = self.outgoing.recv() => send(&mut writer, &ask).await?,
                line = lines.next() => {
                    let Some(line) = line? else { return Ok(()) };
                    let answer: Answer = serde_json::from_slice(&line)?;
                    let waiting = self.bridge.state.lock().unwrap().waiting.remove(&answer.id());
                    if let Some(waiting) = waiting {
                        let _ = waiting.send(answer);
                    }
                }
            }
        }
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut state = self.bridge.state.lock().unwrap();
        state.asks = None;
        // Dropping the senders refuses every action still waiting.
        state.waiting.clear();
    }
}

/// The host's end. Returns once the daemon on `path` asks `hook` about every
/// action. The future it returns answers until the daemon closes, and has to
/// be polled: run it on a task of its own.
pub async fn attach(
    path: &str,
    hook: Arc<dyn HostPolicyHook>,
) -> Result<impl Future<Output = Result<()>> + Send + 'static> {
    let mut stream = LocalIpcStream::connect(path, ConnectPolicy::STARTUP).await?;
    send(&mut stream, &DaemonRequest::new(METHOD)).await?;
    let (reader, writer) = tokio::io::split(stream);
    let mut lines = Lines::new(BufReader::new(reader), MAX_REPLY);
    let accepted = tokio::time::timeout(DECIDE_LIMIT, lines.next())
        .await
        .context("the daemon did not accept a policy host in time")??
        .context("the daemon closed the policy channel")?;
    let accepted: DaemonResponse = serde_json::from_slice(&accepted)?;
    if !accepted.ok {
        bail!(
            "{}",
            accepted
                .error
                .as_deref()
                .unwrap_or("the daemon refused the policy host")
        );
    }
    Ok(answer(lines, writer, hook))
}

async fn answer(
    mut lines: Lines<impl AsyncBufRead + Unpin>,
    mut writer: impl AsyncWrite + Unpin,
    hook: Arc<dyn HostPolicyHook>,
) -> Result<()> {
    // A prompt on screen must not hold up the rules for another session.
    let mut tasks = tokio::task::JoinSet::new();
    let mut prompts = HashMap::new();
    let (answers, mut ready) = mpsc::unbounded_channel();
    loop {
        tokio::select! {
            Some(answer) = ready.recv() => {
                send(&mut writer, &answer).await?;
                while let Some(done) = tasks.try_join_next() {
                    if done.is_err_and(|error| error.is_panic()) {
                        bail!("the policy hook panicked");
                    }
                }
            }
            line = lines.next() => {
                let Some(line) = line? else { return Ok(()) };
                let (hook, answers) = (hook.clone(), answers.clone());
                match serde_json::from_slice(&line)? {
                    Ask::Decide { id, action } => {
                        tasks.spawn(async move {
                            let decision = hook.decide(&action).await;
                            let _ = answers.send(Answer::Decide { id, decision });
                        });
                    }
                    Ask::Confirm { id, action, reason } => {
                        let prompt = tasks.spawn(async move {
                            let confirmed = hook.confirm(&action, &reason).await;
                            let _ = answers.send(Answer::Confirm { id, confirmed });
                        });
                        prompts.retain(|_, prompt: &mut tokio::task::AbortHandle| !prompt.is_finished());
                        prompts.insert(id, prompt);
                    }
                    Ask::Cancel { id } => {
                        if let Some(prompt) = prompts.remove(&id) {
                            prompt.abort();
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Rules;
    static OPEN_PROMPTS: AtomicUsize = AtomicUsize::new(0);

    #[async_trait]
    impl HostPolicyHook for Rules {
        async fn decide(&self, action: &HostAction) -> HostDecision {
            match action.text.as_deref() {
                Some("secret") => HostDecision::Deny {
                    reason: "no secrets".into(),
                },
                Some(_) => HostDecision::RequireConfirmation {
                    reason: "typing".into(),
                },
                None => HostDecision::Allow,
            }
        }

        async fn confirm(&self, action: &HostAction, reason: &str) -> bool {
            struct Prompt;
            impl Drop for Prompt {
                fn drop(&mut self) {
                    OPEN_PROMPTS.fetch_sub(1, Ordering::SeqCst);
                }
            }
            OPEN_PROMPTS.fetch_add(1, Ordering::SeqCst);
            let _prompt = Prompt;
            if action.text.as_deref() == Some("wait") {
                std::future::pending::<()>().await;
            }
            reason == "typing" && action.text.as_deref() == Some("yes")
        }
    }

    fn connect(bridge: &Arc<Bridge>) -> [tokio::task::JoinHandle<Result<()>>; 2] {
        let (daemon, host) = tokio::io::duplex(1 << 16);
        let (reader, writer) = tokio::io::split(daemon);
        let seat = bridge.claim().unwrap();
        let served = tokio::spawn(seat.serve(BufReader::new(reader), writer));
        let (reader, writer) = tokio::io::split(host);
        let lines = Lines::new(BufReader::new(reader), MAX_REPLY);
        [served, tokio::spawn(answer(lines, writer, Arc::new(Rules)))]
    }

    fn typed(text: Option<&str>) -> HostAction {
        HostAction {
            verb: "type_text".into(),
            text: text.map(str::to_owned),
            ..Default::default()
        }
    }

    async fn until(holds: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !holds() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_host_process_decides_and_its_absence_refuses() {
        let optional = Bridge::new(false);
        assert_eq!(optional.decide(&typed(None)).await, HostDecision::Allow);
        let bridge = Bridge::new(true);
        let refused = |decision| matches!(decision, HostDecision::Deny { .. });
        assert!(refused(bridge.decide(&typed(None)).await));

        let [served, host] = connect(&bridge);
        assert!(bridge.claim().is_err(), "one host at a time");
        assert_eq!(bridge.decide(&typed(None)).await, HostDecision::Allow);
        assert_eq!(
            bridge.decide(&typed(Some("secret"))).await,
            HostDecision::Deny {
                reason: "no secrets".into()
            }
        );
        assert!(bridge.confirm(&typed(Some("yes")), "typing").await);
        assert!(!bridge.confirm(&typed(Some("no")), "typing").await);

        // A caller that gives up closes the prompt. Rules keep answering
        // while one is open.
        let waiting = tokio::spawn({
            let bridge = bridge.clone();
            async move { bridge.confirm(&typed(Some("wait")), "typing").await }
        });
        until(|| OPEN_PROMPTS.load(Ordering::SeqCst) == 1).await;
        assert_eq!(bridge.decide(&typed(None)).await, HostDecision::Allow);
        waiting.abort();
        until(|| OPEN_PROMPTS.load(Ordering::SeqCst) == 0).await;

        // A host that dies with a prompt open has not agreed.
        let waiting = tokio::spawn({
            let bridge = bridge.clone();
            async move { bridge.confirm(&typed(Some("wait")), "typing").await }
        });
        until(|| OPEN_PROMPTS.load(Ordering::SeqCst) == 1).await;
        host.abort();
        assert!(!waiting.await.unwrap());
        served.await.unwrap().unwrap();
        assert!(refused(bridge.decide(&typed(None)).await));

        // It may come back.
        let _tasks = connect(&bridge);
        assert_eq!(bridge.decide(&typed(None)).await, HostDecision::Allow);
    }

    #[tokio::test]
    async fn a_host_that_attached_once_is_never_optional_again() {
        let bridge = Bridge::new(false);
        drop(bridge.claim().unwrap());
        assert!(matches!(
            bridge.decide(&typed(None)).await,
            HostDecision::Deny { .. }
        ));
    }
}
