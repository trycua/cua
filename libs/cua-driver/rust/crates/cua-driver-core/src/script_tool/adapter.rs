// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Let a trusted adapter supply a different JS API for one registry-admitted
//! run_script. No wire option can install an adapter. The calling task owns
//! every host operation, including cancellation, deadline and focus cleanup.

use std::future::Future;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

pub use super::engine::HostError;

#[derive(Clone, Copy)]
pub struct ScriptApi {
    pub factory: &'static str,
    pub prepare: fn(&str) -> Result<String, String>,
}

#[async_trait]
pub trait ScriptHost: Send {
    async fn call(&mut self, op: &str, args: Value) -> Result<Value, HostError>;
}

struct Request {
    op: String,
    args: Value,
    reply: oneshot::Sender<Result<Value, HostError>>,
}

tokio::task_local! {
    static ADAPTER: (ScriptApi, mpsc::Sender<Request>);
}

pub(super) fn api() -> Option<ScriptApi> {
    ADAPTER.try_with(|(api, _)| *api).ok()
}

pub(super) async fn dispatch(op: &str, args: Value) -> Result<Value, HostError> {
    let (reply, result) = oneshot::channel();
    let tx = ADAPTER.with(|(_, tx)| tx.clone());
    let cancelled = |_| HostError::new("script stopped", "cancelled");
    tx.send(Request {
        op: op.into(),
        args,
        reply,
    })
    .await
    .map_err(|_| HostError::new("script stopped", "cancelled"))?;
    result.await.map_err(cancelled)?
}

/// Poll the host on the same task as the SDK call. In particular, if the
/// registry refuses the call, the host never runs. If the engine times out,
/// drop the in-flight operation before returning.
pub async fn with_api<F: Future>(api: ScriptApi, host: &mut impl ScriptHost, call: F) -> F::Output {
    let (tx, mut rx) = mpsc::channel::<Request>(1);
    let run = ADAPTER.scope((api, tx), call);
    tokio::pin!(run);
    loop {
        tokio::select! {
            result = &mut run => return result,
            Some(request) = rx.recv() => {
                tokio::select! {
                    biased;
                    result = &mut run => return result,
                    reply = host.call(&request.op, request.args) => {
                        let _ = request.reply.send(reply);
                    }
                }
            }
        }
    }
}

/// Capture on the submitting task before handing a trusted operation to
/// the Windows SDK executor. No session or authorization is supplied here.
#[cfg(any(target_os = "windows", test))]
pub fn inherit<F: Future>(future: F) -> impl Future<Output = F::Output> {
    let adapter = ADAPTER.try_with(Clone::clone).ok();
    let input = crate::browser::ScriptInput::current();
    async move {
        let future = async move {
            match input {
                Some(gesture) => gesture.scope(future).await,
                None => future.await,
            }
        };
        match adapter {
            Some(a) => ADAPTER.scope(a, future).await,
            None => future.await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::ScriptInput;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    struct Host {
        seen: Arc<AtomicBool>,
    }
    #[async_trait]
    impl ScriptHost for Host {
        async fn call(&mut self, op: &str, args: Value) -> Result<Value, HostError> {
            self.seen.store(true, Ordering::Release);
            if op == "block" {
                return std::future::pending().await;
            }
            Ok(args)
        }
    }

    #[tokio::test]
    async fn only_the_submitted_operation_inherits_the_adapter() {
        let mut host = Host {
            seen: Arc::new(AtomicBool::new(false)),
        };
        let desc = ScriptApi {
            factory: "test",
            prepare: |s| Ok(s.to_owned()),
        };
        with_api(desc, &mut host, async {
            assert!(api().is_some());
            tokio::spawn(async { assert!(api().is_none()) })
                .await
                .unwrap();
            let click = ScriptInput::click(&json!({"count":2})).unwrap();
            click
                .scope(async {
                    let work = inherit(async {
                        assert!(ScriptInput::current().is_some());
                        assert_eq!(api().unwrap().factory, "test");
                        dispatch("echo", json!(42)).await.unwrap()
                    });
                    assert_eq!(tokio::spawn(work).await.unwrap(), json!(42));
                })
                .await;
        })
        .await;
        assert!(host.seen.load(Ordering::Acquire));
        assert!(api().is_none() && ScriptInput::current().is_none());
    }

    #[tokio::test]
    async fn registry_refusal_and_cancellation_cannot_leave_pending_input() {
        let seen = Arc::new(AtomicBool::new(false));
        let mut host = Host { seen: seen.clone() };
        let desc = ScriptApi {
            factory: "test",
            prepare: |s| Ok(s.to_owned()),
        };
        assert_eq!(
            with_api(desc, &mut host, async { "refused" }).await,
            "refused"
        );
        assert!(!seen.load(Ordering::Acquire));
        let result=tokio::time::timeout(Duration::from_secs(2),with_api(desc,&mut host,async {
            tokio::select!{
                _=dispatch("block",Value::Null)=>panic!("should still be pending"),
                _=async {while !seen.load(Ordering::Acquire){tokio::task::yield_now().await;}}=>42
            }
        })).await;
        assert_eq!(result.unwrap(), 42);
        assert!(api().is_none());
    }
}
