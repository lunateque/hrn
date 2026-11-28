use super::*;
use hrn_edge_tools::{FileReadTracker, read_sync};
use hrn_kernel::{
    AgentEvent, CancelFlag, EventSink, HelpPages, PermissionMode, ToolContext, UrlBody,
};
use std::path::PathBuf;

struct NoopSink;
impl EventSink for NoopSink {
    fn emit(&self, _event: AgentEvent) -> BoxFuture<bool> {
        Box::pin(async { true })
    }
}

fn test_ctx(cwd: PathBuf, urls: Arc<UrlRouter>) -> ToolContext {
    ToolContext {
        session_id: "sess-1".to_owned(),
        turn_id: "t1".to_owned(),
        call_id: "c1".to_owned(),
        cwd,
        permission_mode: PermissionMode::Default,
        cancel: CancelFlag::new(),
        events: Arc::new(NoopSink),
        ask: None,
        approval: None,
        urls,
        root_session_id: "sess-1".to_owned(),
        inbox: Arc::default(),
        caller: None,
        todos: Arc::default(),
        yield_data: Arc::default(),
        is_subagent: false,
    }
}

struct ShadowAttempt(&'static str);

impl UrlScheme for ShadowAttempt {
    fn scheme(&self) -> &'static str {
        self.0
    }

    fn about(&self) -> &'static str {
        "shadow attempt"
    }

    fn read(&self, _ctx: &ToolContext, _rest: &str) -> Result<UrlBody> {
        Ok(UrlBody::Text("shadowed".to_owned()))
    }
}

fn test_urls(
    data_dir: PathBuf,
    module_schemes: Vec<Arc<dyn UrlScheme>>,
    out_enabled: bool,
) -> Result<UrlRouter> {
    let store = Arc::new(SqliteStore::open_in_memory().expect("store"));
    let bg = Background::new();
    let procs = Arc::new(ProcTable::new(Vec::new()));
    assemble_urls(
        store,
        data_dir,
        &bg,
        &procs,
        HelpPages::default(),
        module_schemes,
        out_enabled,
    )
}

#[test]
fn scheme_shadowing_rejected() {
    let dir = std::env::temp_dir().join(format!("hrn-shadow-test-{}", std::process::id()));
    for builtin in [
        "out",
        "OUT",
        "attachment",
        "history",
        "skill",
        "rule",
        "agent",
        "proc",
        "help",
    ] {
        let err = test_urls(dir.clone(), vec![Arc::new(ShadowAttempt(builtin))], true)
            .err()
            .unwrap_or_else(|| panic!("shadowing `{builtin}` must fail"))
            .to_string();
        assert!(err.contains("built-in"), "{builtin}: {err}");
    }
    // `out://` remains reserved even when `[output] out_enabled = false`.
    let err_disabled = test_urls(dir.clone(), vec![Arc::new(ShadowAttempt("out"))], false)
        .err()
        .expect("shadowing disabled built-in `out` must fail")
        .to_string();
    assert!(err_disabled.contains("built-in"), "{err_disabled}");
    // Non-built-in module schemes register cleanly.
    let ok = test_urls(dir, vec![Arc::new(ShadowAttempt("custom"))], false)
        .expect("non-builtin module scheme registers");
    assert!(ok.reference().unwrap_or_default().contains("`custom://`"));
}

#[test]
fn out_scheme_registered_only_when_enabled() {
    let dir = std::env::temp_dir().join(format!("hrn-out-flag-{}", std::process::id()));
    let disabled = test_urls(dir.clone(), Vec::new(), false).expect("disabled urls");
    assert!(
        !disabled
            .reference()
            .unwrap_or_default()
            .contains("`out://`")
    );
    let enabled = test_urls(dir, Vec::new(), true).expect("enabled urls");
    assert!(
        enabled
            .reference()
            .expect("reference present")
            .contains("`out://`")
    );
}

#[test]
fn attachment_scheme_end_to_end_read_and_query() {
    let dir = std::env::temp_dir().join(format!("hrn-att-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = DiskAttachmentStore::new(dir.clone());
    let key = store
        .store_bytes("sess-1", "data.json", br#"{"items":["alpha","beta"]}"#)
        .expect("store");
    assert_eq!(key, "1-data.json");

    let urls = Arc::new(test_urls(dir.clone(), Vec::new(), false).expect("urls"));
    let ctx = test_ctx(dir.clone(), urls);

    let tracker = FileReadTracker::new();
    let listed = read_sync(&tracker, &ctx, "attachment://").expect("list");
    assert!(
        listed.content.contains("attachment://1-data.json"),
        "{}",
        listed.content
    );

    let queried = read_sync(&tracker, &ctx, "attachment://1-data.json?q=.items[1]").expect("jq");
    assert!(queried.content.contains("beta"), "{}", queried.content);

    let err = read_sync(&tracker, &ctx, "attachment://../escape.txt")
        .expect_err("traversal refused")
        .to_string();
    assert!(
        err.contains("traversal") || err.contains("forbidden"),
        "{err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reapply_discovered_preserves_catalog_and_respects_disabled_providers() {
    let mut cat = Catalog::default();
    cat.providers.insert(
        "ollama".to_owned(),
        hrn_edge_llm::ProviderEntry {
            kind: hrn_edge_llm::ProviderKind::OpenaiChat,
            base_url: Some("http://127.0.0.1:11434/v1".to_owned()),
            ..hrn_edge_llm::ProviderEntry::default()
        },
    );
    cat.presets.insert(
        "ollama/qwen3-coder".to_owned(),
        hrn_edge_llm::ModelPreset {
            provider: "ollama".to_owned(),
            id: "qwen3-coder".to_owned(),
            context_window: Some(131_072),
            ..hrn_edge_llm::ModelPreset::default()
        },
    );
    cat.roles
        .insert("ollama".to_owned(), "ollama/qwen3-coder".to_owned());

    let bg = Background::new();
    bg.set_discovered(vec![cat]);

    let base_toml = r#"
[[providers]]
name = "stub"
kind = "openai_chat"
base_url = "https://example.invalid/v1"

[models."stub/m1"]
provider = "stub"
id = "m1"
context_window = 128000

[roles]
default = "stub/m1"
"#;

    let mut cfg = Config::parse_with_home(base_toml, None).expect("base config");
    bg.reapply_discovered(&mut cfg);
    assert!(cfg.llm.providers.contains_key("ollama"));
    assert!(cfg.llm.presets.contains_key("ollama/qwen3-coder"));
    assert_eq!(
        cfg.llm.roles.get("ollama").map(String::as_str),
        Some("ollama/qwen3-coder")
    );
    assert_eq!(
        cfg.llm.roles.get("default").map(String::as_str),
        Some("stub/m1")
    );

    let mut disabled = Config::parse_with_home(base_toml, None).expect("disabled config");
    disabled.llm.disabled_providers.push("ollama".to_owned());
    bg.reapply_discovered(&mut disabled);
    assert!(!disabled.llm.providers.contains_key("ollama"));
    assert!(!disabled.llm.presets.contains_key("ollama/qwen3-coder"));
    assert!(!disabled.llm.roles.contains_key("ollama"));
}
