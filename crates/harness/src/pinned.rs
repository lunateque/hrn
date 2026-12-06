//! Generic zero-argument pinned tool wrapper ([`PinnedTool`]) exposing a fixed invocation of an
//! underlying tool (such as pinned verification `check` commands) to a scoped worker without
//! granting arbitrary command execution.

use hrn_kernel::{
    BoxFuture, Result, Tool, ToolApproval, ToolContext, ToolEffect, ToolOutput, ToolSpec,
};
use serde_json::{Value, json};
use std::sync::Arc;

/// Wraps an inner [`Tool`] with pre-bound immutable arguments and a zero-argument JSON Schema.
pub struct PinnedTool {
    name: String,
    description: String,
    inner: Arc<dyn Tool>,
    fixed_args: Value,
}

impl PinnedTool {
    /// Construct a zero-argument pinned tool delegating to `inner` with `fixed_args`.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        inner: Arc<dyn Tool>,
        fixed_args: Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            inner,
            fixed_args,
        }
    }

    /// Wrap the registered `check` tool with a fixed list of caller-authorized verification
    /// commands so a path-scoped worker can run only those checks.
    #[must_use]
    pub fn pinned_check(inner: Arc<dyn Tool>, commands: &[String]) -> Self {
        let preview = commands.join(" && ");
        Self::new(
            "check",
            format!("Run the caller-pinned verification check(s): `{preview}`."),
            inner,
            json!({ "commands": commands }),
        )
    }
}

impl Tool for PinnedTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        self.inner.effect()
    }

    fn approval(&self, _args: &Value) -> ToolApproval {
        // Pinned invocations were explicitly authorized by the parent/caller.
        ToolApproval::read()
    }

    fn summarize_call(&self, _args: &Value) -> String {
        self.inner.summarize_call(&self.fixed_args)
    }

    fn execute(&self, ctx: &ToolContext, _args: Value) -> BoxFuture<Result<ToolOutput>> {
        self.inner.execute(ctx, self.fixed_args.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{block_on, hook_ctx};
    use std::sync::Mutex;

    struct EchoTool(Arc<Mutex<Option<Value>>>);

    impl Tool for EchoTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "check".into(),
                description: "echo".into(),
                parameters: json!({"type": "object"}),
            }
        }
        fn execute(&self, _ctx: &ToolContext, args: Value) -> BoxFuture<Result<ToolOutput>> {
            *self.0.lock().expect("lock") = Some(args.clone());
            Box::pin(async move { Ok(ToolOutput::ok(args.to_string())) })
        }
    }

    #[test]
    fn pinned_tool_ignores_caller_args_and_forwards_fixed_args() {
        let seen = Arc::new(Mutex::new(None));
        let pinned = PinnedTool::pinned_check(
            Arc::new(EchoTool(Arc::clone(&seen))),
            &["cargo test -p hrn-kernel".into()],
        );
        assert_eq!(pinned.spec().name, "check");
        assert_eq!(pinned.spec().parameters["properties"], json!({}));

        let out =
            block_on(pinned.execute(&hook_ctx(), json!({"command": "rm -rf /"}))).expect("execute");
        assert!(!out.is_error);
        assert_eq!(
            seen.lock().expect("lock").as_ref(),
            Some(&json!({"commands": ["cargo test -p hrn-kernel"]}))
        );
    }
}
