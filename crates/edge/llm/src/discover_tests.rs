use super::*;
use crate::common::testutil::{http_reply, serve};
use std::time::Instant;

#[tokio::test]
async fn ollama_discovery_from_stub() {
    let (base, _seen) = serve(3, |idx, head| {
        let first_line = head.lines().next().unwrap_or("");
        if first_line.starts_with("GET /api/tags") {
            http_reply(
                "200 OK",
                "application/json",
                r#"{"models":[{"name":"gpt-oss:20b"},{"name":"plain-local:latest"}]}"#,
            )
        } else if first_line.starts_with("POST /api/show") && idx == 1 {
            http_reply(
                "200 OK",
                "application/json",
                r#"{"model_info":{"llama.context_length":65536},"capabilities":["completion","tools","thinking"]}"#,
            )
        } else {
            http_reply("200 OK", "application/json", r#"{"model_info":{}}"#)
        }
    })
    .await;

    let http = HttpClient::new().expect("http");
    let cat = discover_ollama(&http, Some(&base), Duration::from_secs(2))
        .await
        .expect("ollama catalog");
    assert!(cat.providers.contains_key("ollama"));
    let gpt = &cat.presets["ollama/gpt-oss:20b"];
    assert_eq!(gpt.context_window, Some(65_536));
    assert_eq!(gpt.max_tokens, Some(8_192));
    assert_eq!(gpt.reasoning, Some(true));

    let plain = &cat.presets["ollama/plain-local:latest"];
    assert_eq!(plain.context_window, Some(128_000));
    assert_eq!(plain.max_tokens, Some(8_192));

    // Server down: pick an unused ephemeral port (bind then drop) and assert <300 ms, no error.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind");
    let closed_port = listener.local_addr().expect("addr").port();
    drop(listener);
    let dead_url = format!("http://127.0.0.1:{closed_port}");
    let start = Instant::now();
    let down = discover_ollama(&http, Some(&dead_url), DEFAULT_OLLAMA_TIMEOUT).await;
    let elapsed = start.elapsed();
    assert!(down.is_none());
    assert!(
        elapsed < Duration::from_millis(300),
        "ollama offline probe took {elapsed:?} (budget <300ms)"
    );
}

#[tokio::test]
async fn openrouter_discovery_filters_tools_only_and_parses_price() {
    let (base, _seen) = serve(1, |_idx, _head| {
        http_reply(
            "200 OK",
            "application/json",
            r#"{"data":[
                {"id":"anthropic/claude-sonnet-4.6","name":"Claude Sonnet","context_length":1000000,"supported_parameters":["tools","reasoning"],"pricing":{"prompt":"0.000003","completion":"0.000015"},"top_provider":{"max_completion_tokens":64000}},
                {"id":"no-tools/model","name":"Chat Only","context_length":32768,"supported_parameters":["temperature"]}
            ]}"#,
        )
    })
    .await;

    let tmp = std::env::temp_dir().join(format!("hrn-or-key-{}.key", std::process::id()));
    std::fs::write(&tmp, "sk-or-test").expect("key");
    let entry = ProviderEntry {
        kind: ProviderKind::OpenaiChat,
        base_url: Some(base),
        token_file: Some(tmp.to_string_lossy().into_owned()),
        ..ProviderEntry::default()
    };
    let http = HttpClient::new().expect("http");
    let cat = discover_openrouter(&http, &entry, Duration::from_secs(2))
        .await
        .expect("openrouter catalog");
    assert!(
        cat.presets
            .contains_key("openrouter/anthropic/claude-sonnet-4.6")
    );
    assert!(!cat.presets.contains_key("openrouter/no-tools/model"));
    let p = &cat.presets["openrouter/anthropic/claude-sonnet-4.6"];
    assert_eq!(p.context_window, Some(1_000_000));
    assert_eq!(p.max_tokens, Some(64_000));
    assert_eq!(p.thinking_format.as_deref(), Some("openrouter"));
    let price = p.price.expect("price");
    assert!((price.input - 3.0).abs() < 1e-6);
    assert!((price.output - 15.0).abs() < 1e-6);
    let _ = std::fs::remove_file(&tmp);
}

#[tokio::test]
async fn openai_models_list_and_cache_roundtrip() {
    let (base, _seen) = serve(1, |_idx, _head| {
        http_reply(
            "200 OK",
            "application/json",
            r#"{"data":[{"id":"gpt-oss-120b","context_window":131072}]}"#,
        )
    })
    .await;
    let entry = ProviderEntry {
        kind: ProviderKind::OpenaiChat,
        base_url: Some(base),
        ..ProviderEntry::default()
    };
    let http = HttpClient::new().expect("http");
    let cat = openai_models_list(&http, "groq", &entry, Duration::from_secs(2))
        .await
        .expect("models list");
    assert_eq!(
        cat.presets["groq/gpt-oss-120b"].context_window,
        Some(131_072)
    );

    let dir = std::env::temp_dir().join(format!("hrn-cat-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    save_cache(&dir, "groq", &cat);
    let loaded = load_cache(&dir, "groq").expect("cached");
    assert_eq!(
        loaded.presets["groq/gpt-oss-120b"].context_window,
        Some(131_072)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
