// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A script cannot stand in for a destructive-tool confirmation. Prepare
//! exactly one ref, then require a separate browser_download call through
//! normal MCP admission. Only that call can have host approval evidence.

use super::*;

pub(in crate::live) struct Download {
    pub(super) request: Value,
    params: Value,
}

impl Download {
    pub(in crate::live) fn tool() -> Value {
        json!({
            "name":"browser_download",
            "description":"Save one pending page.download after host approval. Repeat its exact request and specify the approved absolute directory. A new browser call expires the request.",
            "annotations":{"readOnlyHint":false,"destructiveHint":true,"openWorldHint":true},
            "inputSchema":{"type":"object","additionalProperties":false,
                "properties":{"request":{"type":"string"},"ref":{"type":"string"},
                    "destinationRoot":{"type":"string"},"timeoutMs":{"type":"integer","minimum":1}},
                "required":["request","ref","destinationRoot"]}
        })
    }

    pub(super) fn new(params: Value, opts: &Value) -> Result<Self> {
        let mut request = json!({"request":uuid::Uuid::new_v4().to_string(),"ref":params["ref"]});
        if let Some(root) = opts.get("destinationRoot") {
            ensure!(
                std::path::Path::new(string(root)?).is_absolute(),
                "expected absolute destinationRoot"
            );
            request["destinationRoot"] = root.clone();
        }
        if let Some(timeout) = opts.get("timeoutMs") {
            ensure!(
                timeout.as_u64().is_some_and(|n| n > 0),
                "expected positive timeoutMs"
            );
            request["timeoutMs"] = timeout.clone();
        }
        Ok(Self { request, params })
    }

    pub(in crate::live) fn consume(mut self, args: Value, session: &str) -> Result<Value> {
        let root = string(&args["destinationRoot"])?;
        ensure!(
            std::path::Path::new(root).is_absolute(),
            "expected absolute destinationRoot"
        );
        if self.request.get("destinationRoot").is_none() {
            self.request["destinationRoot"] = json!(root);
        }
        ensure!(self.request == args, "pending download request changed");
        self.params["session"] = json!(session);
        self.params["destination_root"] = json!(root);
        if let Some(ms) = args.get("timeoutMs") {
            self.params["timeout_ms"] = ms.clone();
        }
        Ok(self.params)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_requires_the_exact_call_and_never_supplies_approval() {
        let dir = std::env::temp_dir();
        let new = |opts: Value| {
            Download::new(json!({"target_id":"t","tab_id":"tab","ref":"p7:1"}), &opts).unwrap()
        };
        for key in [
            "ref",
            "request",
            "target_id",
            "approved",
            "_session_id",
            "destinationRoot",
            "timeoutMs",
        ] {
            let pending = new(json!({"destinationRoot":dir}));
            let mut changed = pending.request.clone();
            changed[key] = json!("other");
            assert!(pending.consume(changed, "owner").is_err());
        }
        for opts in [json!(null), json!({"destinationRoot":dir})] {
            let pending = new(opts);
            let mut request = pending.request.clone();
            request["destinationRoot"] = json!(dir);
            let args = pending.consume(request, "owner").unwrap();
            assert_eq!(
                args,
                json!({"target_id":"t","tab_id":"tab","ref":"p7:1","session":"owner","destination_root":dir})
            );
        }
    }
}
