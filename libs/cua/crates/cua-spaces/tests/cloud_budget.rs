// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The cloud budget limits what agents spend, so an agent reads it and only
//! a person changes it: over MCP, through the daemon's tool call, and in a
//! plan's own $/hour cap.

use cua_spaces::Spaces;
use cua_spaces::elastic::{ElasticPolicy, refuse_budget_change_by_agent};
use cua_spaces::extension::Caller;
use cua_spaces::mcp::{McpServer, ToolOutcome};
use serde_json::{Value, json};

struct World {
    _home: tempfile::TempDir,
    spaces: Spaces,
    mcp: McpServer,
}

fn world() -> World {
    let home = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder().home(home.path()).build();
    World {
        _home: home,
        mcp: McpServer::new(spaces.clone()),
        spaces,
    }
}

/// What an MCP client (an agent) gets for a `tools/call`.
async fn as_agent(w: &World, tool: &str, arguments: Value) -> Value {
    w.mcp
        .handle(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}
        }))
        .await
        .unwrap()
}

fn refused(r: &Value) -> bool {
    r.get("error").is_some() || r["result"]["isError"] == json!(true)
}

fn body(o: &ToolOutcome) -> Value {
    serde_json::from_str(o.first_text().unwrap()).unwrap()
}

/// Every way to loosen, drop or first set a cap, and lowering one too.
fn changes() -> Vec<Value> {
    vec![
        json!({"max_usd_per_hour": 1000.0}),
        json!({"monthly_usd": 100000.0}),
        json!({"max_usd_per_hour": 0.5}),
        json!({"monthly_usd": 0}),
        json!({"max_new_hosts": 100}),
        json!({"autoscale": true}),
        json!({"autoscale": false}),
        json!({"warm": true}),
        json!({"allow_metal": true}),
        json!({"max_usd_per_hour": null, "monthly_usd": 9999.0}),
        json!({"a_field_added_later": 1}),
    ]
}

#[tokio::test]
async fn an_agent_reads_the_budget() {
    let w = world();
    let listed = w.mcp.tools_list();
    let tools = listed["tools"].as_array().unwrap();
    let read = tools.iter().find(|t| t["name"] == "cloud_budget").unwrap();
    assert_eq!(read["annotations"]["readOnlyHint"], json!(true));
    assert!(tools.iter().all(|t| t["name"] != "cloud_budget_set"));

    // Fields sent as null set nothing: still a read.
    for arguments in [json!({}), json!({"monthly_usd": null, "warm": null})] {
        let r = as_agent(&w, "cloud_budget", arguments).await;
        assert!(!refused(&r), "{r}");
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        let v: Value = serde_json::from_str(text).unwrap();
        assert_eq!(v["policy"]["max_usd_per_hour"], json!(3.0));
        assert_eq!(v["policy"]["monthly_usd"], json!(50.0));
        assert!(v["month_usd"].is_number() && v["running_usd_per_hour"].is_number());
    }
}

#[tokio::test]
async fn an_agent_never_changes_the_budget() {
    let w = world();
    for change in changes() {
        for tool in ["cloud_budget", "cloud_budget_set"] {
            let r = as_agent(&w, tool, change.clone()).await;
            assert!(refused(&r), "{tool} {change}: {r}");
        }
        // The read tool sets nothing for anyone, however it is reached.
        let o = w.mcp.call("cloud_budget", change.clone()).await;
        assert!(o.is_error, "{change}");
    }
    let r = as_agent(&w, "cloud_budget_set", json!({})).await;
    assert!(refused(&r), "cloud_budget_set {{}}: {r}");
    assert_eq!(w.spaces.elastic_policy(), ElasticPolicy::default());
}

#[tokio::test]
async fn only_this_computers_user_sets_it_through_the_daemon() {
    let w = world();
    let others = [
        Caller::Relay {
            account: "user-2".into(),
            name: None,
            role: "shared".into(),
        },
        Caller::Agent {
            name: "researcher".into(),
            space: "local:lab".into(),
        },
        Caller::Member {
            handle: "helper".into(),
            space: "local:lab".into(),
        },
    ];
    for caller in others {
        for change in changes() {
            let o = caller
                .clone()
                .scope(w.mcp.call("cloud_budget_set", change.clone()))
                .await;
            assert!(o.is_error, "{caller:?} {change}");
            let kind = &o.structured.as_ref().unwrap()["error"]["kind"];
            assert_eq!(kind, "permission_denied", "{caller:?}");
        }
        let o = caller
            .clone()
            .scope(w.mcp.call("cloud_budget_set", json!({})))
            .await;
        assert!(o.is_error, "{caller:?} empty");
        let kind = &o.structured.as_ref().unwrap()["error"]["kind"];
        assert_eq!(kind, "permission_denied", "{caller:?}");
    }
    assert_eq!(w.spaces.elastic_policy(), ElasticPolicy::default());

    // The person at this computer (the CLI, an app) raises and lowers it.
    for cap in [20.0, 1.5] {
        let o = w
            .mcp
            .call("cloud_budget_set", json!({"max_usd_per_hour": cap}))
            .await;
        assert!(!o.is_error, "{:?}", o.first_text());
        assert_eq!(body(&o)["policy"]["max_usd_per_hour"], json!(cap));
        assert_eq!(w.spaces.elastic_policy().max_usd_per_hour, cap);
    }
    assert_eq!(w.spaces.elastic_policy().monthly_usd, 50.0);
    // A field it does not know is an error, not a silent no-op.
    let o = w
        .mcp
        .call("cloud_budget_set", json!({"max_per_hour": 9}))
        .await;
    assert!(o.is_error);
}

#[tokio::test]
async fn a_plans_own_cap_only_lowers_the_budgets() {
    let w = world();
    for (asked, applied) in [(1000.0, 3.0), (0.5, 0.5)] {
        let o = w
            .mcp
            .call("cloud_plan", json!({"max_usd_per_hour": asked}))
            .await;
        assert!(!o.is_error, "{:?}", o.first_text());
        let used = &body(&o)["pool"]["constraints"]["max_usd_per_hour"];
        assert_eq!(used, &json!(applied), "asked {asked}");
    }
    let bad = w
        .mcp
        .call("cloud_plan", json!({"max_usd_per_hour": -1.0}))
        .await;
    assert!(bad.is_error, "negative cap should be rejected");
}

#[test]
fn an_agents_shell_is_refused_and_a_persons_is_not() {
    assert!(refuse_budget_change_by_agent(None).is_ok());
    let e = refuse_budget_change_by_agent(Some("claude-code")).unwrap_err();
    assert!(e.to_string().contains("only a person can"), "{e}");
    assert_eq!(e.tag(), "permission_denied");
}

/// A tool call needs the stack of the tool it runs, not of every tool the
/// server has: one that reaches a Space and one that does not fit in half of
/// a default thread stack, unoptimized. (CI gives test threads more, so the
/// size is set here.)
#[test]
fn a_tool_call_fits_a_small_stack() {
    let calls = || async {
        let w = world();
        let caller = Caller::Relay {
            account: "user-2".into(),
            name: None,
            role: "shared".into(),
        };
        let o = caller
            .scope(w.mcp.call("cloud_budget_set", json!({})))
            .await;
        assert!(o.is_error);
        for tool in ["space_bash", "agent_status", "agent_start"] {
            let arguments = json!({
                "space": "local:none", "command": "true", "run_id": "r", "agent": "codex", "prompt": "hi",
            });
            assert!(refused(&as_agent(&w, tool, arguments).await), "{tool}");
        }
    };
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(calls())
        })
        .unwrap()
        .join()
        .unwrap();
}
