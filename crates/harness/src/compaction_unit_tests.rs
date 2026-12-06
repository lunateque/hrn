use super::*;
use crate::summary::{build_summary_prompt, extract_modified_files, extract_todos, plan_summary};
use hrn_kernel::{ImageAttachment, TodoItem, ToolCall};
use serde_json::{Value, json};

fn node(id: &str, payload: DagPayload) -> DagNode {
    DagNode {
        id: id.into(),
        session_id: "s1".into(),
        parent_id: None,
        created_at_ms: 0,
        payload,
    }
}

fn msg_node(id: &str, msg: Msg) -> DagNode {
    node(
        id,
        DagPayload::Message {
            turn_id: "t".into(),
            msg,
        },
    )
}

fn call(id: &str, name: &str, args: &Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args.to_string(),
        signature: None,
    }
}

fn read_result(id: &str, key: &str, body: &str) -> Msg {
    let mut m = Msg::tool_result(id, "read", body);
    m.read_key = Some(key.into());
    m
}

#[test]
fn batched_supersede_overlay_plans_above_threshold_without_mutating_pure_projection() {
    let big = "line\n".repeat(400);
    let args = json!({"path": "src/main.rs"});
    let mut nodes = vec![
        msg_node("1", Msg::user("inspect")),
        msg_node(
            "2",
            Msg::assistant_tool_calls("", None, vec![call("c1", "read", &args)]),
        ),
        msg_node("3", read_result("c1", "/w/src/main.rs:1-400#1111", &big)),
        msg_node(
            "4",
            Msg::assistant_tool_calls("", None, vec![call("c2", "read", &args)]),
        ),
        // Different #TAG (file edited): not deduped, but supersedes #1111 by path:spans.
        msg_node("5", read_result("c2", "/w/src/main.rs:1-400#2222", &big)),
        // Same file, different range: must NOT be superseded by (or supersede) the others.
        msg_node("6", read_result("c3", "/w/src/main.rs:500-900#2222", &big)),
    ];
    let policy = CompactionPolicy::default();
    // Before overlay commit, pure `project_branch` keeps node 3 verbatim (prefix-stable).
    let before = project_branch(&nodes, &policy);
    assert_eq!(
        before.messages.get(2).map(|m| m.content.len()),
        Some(big.len())
    );

    let plan = plan_projection_overlay(&nodes, &policy).expect("overlay due above threshold");
    assert_eq!(plan.elisions.len(), 1);
    assert!(plan.elisions.contains_key("3"));
    nodes.push(node(
        "ov1",
        DagPayload::Summary {
            covers_node_id: plan.covers_node_id.clone(),
            text: plan.summary_text.clone(),
            method: Some("shake".into()),
            preserve: Some(plan.preserve_value()),
        },
    ));
    let after = project_branch(&nodes, &policy);
    assert!(
        after
            .messages
            .get(2)
            .is_some_and(|m| m.content.contains("superseded"))
    );
    assert_eq!(
        after.messages.get(4).map(|m| m.content.len()),
        Some(big.len())
    );
    assert_eq!(
        after.messages.get(5).map(|m| m.content.len()),
        Some(big.len())
    );
    // Re-planning after commit produces nothing.
    assert!(plan_projection_overlay(&nodes, &policy).is_none());
}

#[test]
fn small_reclaimable_share_leaves_history_untouched() {
    let big = "x".repeat(300);
    let huge = "y".repeat(60_000);
    let nodes = vec![
        msg_node("1", read_result("c1", "/a:1-9#1111", &big)),
        msg_node("2", read_result("c2", "/a:1-9#2222", &big)),
        msg_node("3", Msg::assistant(huge)),
    ];
    assert!(plan_projection_overlay(&nodes, &CompactionPolicy::default()).is_none());
}

fn long_session(turns: usize) -> Vec<DagNode> {
    let mut nodes = Vec::new();
    for t in 0..turns {
        nodes.push(msg_node(
            &format!("u{t}"),
            Msg::user(format!("question {t}")),
        ));
        nodes.push(msg_node(
            &format!("a{t}"),
            Msg::assistant_tool_calls(
                "",
                None,
                vec![call(&format!("c{t}"), "read", &json!({"path": "f"}))],
            ),
        ));
        nodes.push(msg_node(
            &format!("r{t}"),
            Msg::tool_result(format!("c{t}"), "read", "ok"),
        ));
        nodes.push(msg_node(
            &format!("f{t}"),
            Msg::assistant(format!("answer {t}")),
        ));
    }
    nodes
}

#[test]
fn summary_cut_keeps_the_last_turns_and_never_splits_a_tool_pair() {
    let nodes = long_session(10);
    let plan = plan_summary(&nodes, 3).expect("plan");
    // Tail = last 3 user turns (u7..), so the cut sits right before u7.
    assert_eq!(plan.covers_node_id, "f6");
    assert!(matches!(
        &nodes.get(plan.covers_idx + 1).map(|n| &n.payload),
        Some(DagPayload::Message { msg, .. }) if msg.role == Role::User
    ));
    assert!(
        plan_summary(&long_session(3), 3).is_none(),
        "nothing to fold"
    );
}

#[test]
fn projection_after_summary_is_summary_plus_verbatim_tail() {
    let mut nodes = long_session(10);
    let plan = plan_summary(&nodes, 3).expect("plan");
    nodes.push(node(
        "sum",
        DagPayload::Summary {
            covers_node_id: plan.covers_node_id,
            text: "S".into(),
            method: None,
            preserve: None,
        },
    ));
    nodes.push(msg_node("u10", Msg::user("next")));
    let proj = project_branch(&nodes, &CompactionPolicy::default());
    let first = proj.messages.first().expect("summary msg");
    assert!(first.content.contains("[Conversation summary") && first.content.ends_with('S'));
    // 3 kept turns * 4 messages + the new user message + summary.
    assert_eq!(proj.messages.len(), 1 + 12 + 1);
    assert_eq!(
        proj.messages.get(1).map(|m| m.content.as_str()),
        Some("question 7")
    );
    // A second plan must start after the first cut.
    let again = plan_summary(&nodes, 3);
    assert!(again.is_none_or(|p| p.covers_idx > plan.covers_idx));
}

#[test]
fn projection_carries_remote_preserve_and_snapcompact_images() {
    let nodes = vec![
        msg_node("u0", Msg::user("old")),
        node(
            "s_remote",
            DagPayload::Summary {
                covers_node_id: "u0".into(),
                text: "remote fallback".into(),
                method: Some("remote".into()),
                preserve: Some(json!({
                    "provider": "openai_responses",
                    "output": [{"type": "compaction", "encrypted_content": "blob123"}]
                })),
            },
        ),
        msg_node("u1", Msg::user("after remote")),
    ];
    let proj = project_branch(&nodes, &CompactionPolicy::default());
    let first = proj.messages.first().expect("remote msg");
    assert!(first.content.contains("remote fallback"));
    assert!(
        first
            .read_key
            .as_deref()
            .is_some_and(|k| k.starts_with(REMOTE_COMPACTION_PREFIX) && k.contains("blob123"))
    );

    let img = ImageAttachment {
        media_type: "image/png".into(),
        data_base64: "iVBORw0KGgo=".into(),
        label: Some("snapcompact-page-01.png".into()),
        width: Some(100),
        height: Some(100),
    };
    let snap_nodes = vec![
        msg_node("u0", Msg::user("old")),
        node(
            "s_snap",
            DagPayload::Summary {
                covers_node_id: "u0".into(),
                text: "1 archived page".into(),
                method: Some("snapcompact".into()),
                preserve: Some(json!({ "images": [img] })),
            },
        ),
        msg_node("u1", Msg::user("after snap")),
    ];
    let snap_proj = project_branch(&snap_nodes, &CompactionPolicy::default());
    let snap_first = snap_proj.messages.first().expect("snap msg");
    assert_eq!(snap_first.images.len(), 1);
    assert_eq!(snap_first.images[0].media_type, "image/png");
    assert_eq!(snap_first.images[0].data_base64, "iVBORw0KGgo=");
}

#[test]
fn single_long_agentic_turn_falls_back_to_assistant_step_cut() {
    let mut nodes = vec![msg_node("u", Msg::user("do everything"))];
    for i in 0..20 {
        nodes.push(msg_node(
            &format!("a{i}"),
            Msg::assistant_tool_calls("", None, vec![call(&format!("c{i}"), "bash", &json!({}))]),
        ));
        nodes.push(msg_node(
            &format!("r{i}"),
            Msg::tool_result(format!("c{i}"), "bash", "out"),
        ));
    }
    let plan = plan_summary(&nodes, 3).expect("plan");
    assert!(matches!(
        &nodes.get(plan.covers_idx + 1).map(|n| &n.payload),
        Some(DagPayload::Message { msg, .. }) if msg.role == Role::Assistant
    ));
}

#[test]
fn estimate_counts_tool_call_arguments_and_overhead() {
    let big_args = json!({"content": "z".repeat(40_000)});
    let nodes = vec![msg_node(
        "1",
        Msg::assistant_tool_calls("", None, vec![call("c", "write", &big_args)]),
    )];
    let policy = CompactionPolicy {
        fixed_overhead_tokens: 5,
        ..CompactionPolicy::default()
    };
    assert!(project_branch(&nodes, &policy).estimated_tokens >= 10_000 + 5);
}

#[test]
fn todos_and_modified_files_come_from_the_branch() {
    let nodes = vec![
        msg_node(
            "1",
            Msg::assistant_tool_calls(
                "",
                None,
                vec![
                    call(
                        "t1",
                        "todo",
                        &json!({"items": [{"id": "1", "content": "old", "status": "pending"}]}),
                    ),
                    call("e1", "edit", &json!({"path": "src/a.rs"})),
                ],
            ),
        ),
        msg_node(
            "2",
            Msg::assistant_tool_calls(
                "",
                None,
                vec![
                    call(
                        "t2",
                        "todo",
                        &json!({"items": [{"id": "1", "content": "new", "status": "done"}]}),
                    ),
                    call(
                        "t3",
                        "todo",
                        &json!({"items": [{"content": "bad", "status": "weird"}]}),
                    ),
                    call(
                        "p1",
                        "apply_patch",
                        &json!({"patch": "*** Begin Patch\n*** Update File: src/b.rs\n@@\n-x\n+y\n*** End Patch"}),
                    ),
                ],
            ),
        ),
    ];
    let todos = extract_todos(&nodes);
    assert_eq!(todos.len(), 1);
    assert_eq!(todos.first().map(|t| t.content.as_str()), Some("new"));
    assert_eq!(extract_modified_files(&nodes), ["src/a.rs", "src/b.rs"]);
}

#[test]
fn summary_prompt_mentions_tool_calls_files_and_todos() {
    let msgs = vec![
        Msg::user("fix it"),
        Msg::assistant_tool_calls("", None, vec![call("c", "edit", &json!({"path": "a.rs"}))]),
    ];
    let todos = vec![TodoItem {
        content: "ship".into(),
        status: hrn_kernel::TodoStatus::InProgress,
    }];
    let prompt = build_summary_prompt(&msgs, &todos, &["a.rs".to_owned()]);
    let body = &prompt.get(1).expect("user msg").content;
    assert!(body.contains("edit") && body.contains("[FILES MODIFIED]") && body.contains("ship"));
}

fn turn_msg_node(id: &str, turn_id: &str, msg: Msg) -> DagNode {
    node(
        id,
        DagPayload::Message {
            turn_id: turn_id.into(),
            msg,
        },
    )
}

#[test]
fn project_branch_is_strict_prefix_across_turns_until_overlay_commit() {
    let policy = CompactionPolicy::default();
    let big_read = format!(
        "[src/lib.rs#ABCD] (lines 1-80 of 80)\n{}",
        "1:fn item() {}\n".repeat(40)
    );
    let big_grep = "src/lib.rs:10: match\n".repeat(25);
    let mut nodes: Vec<DagNode> = Vec::new();
    let mut prev_msgs: Vec<Msg> = Vec::new();

    for t in 0..10usize {
        let tid = format!("t{t}");
        nodes.push(turn_msg_node(
            &format!("u{t}"),
            &tid,
            Msg::user(format!("turn {t}")),
        ));
        nodes.push(turn_msg_node(
            &format!("a{t}"),
            &tid,
            Msg::assistant_tool_calls(
                "",
                None,
                vec![
                    call(&format!("r{t}"), "read", &json!({"path": "src/lib.rs"})),
                    call(&format!("g{t}"), "grep", &json!({"pattern": "match"})),
                ],
            ),
        ));
        nodes.push(turn_msg_node(
            &format!("rt{t}"),
            &tid,
            read_result(&format!("r{t}"), "/w/src/lib.rs:1-80#ABCD", &big_read),
        ));
        nodes.push(turn_msg_node(
            &format!("gt{t}"),
            &tid,
            Msg::tool_result(format!("g{t}"), "grep", &big_grep),
        ));
        nodes.push(turn_msg_node(
            &format!("f{t}"),
            &tid,
            Msg::assistant(format!("done {t}")),
        ));

        let cur = project_branch(&nodes, &policy);
        assert!(
            cur.messages.len() > prev_msgs.len(),
            "branch grew on turn {t}"
        );
        assert_eq!(
            &cur.messages[..prev_msgs.len()],
            prev_msgs.as_slice(),
            "projection at turn {t} must keep turn {t}-1 as an exact prefix"
        );
        prev_msgs = cur.messages;
    }
}

#[test]
fn post_overlay_dedup_handles_tag_preservation_legacy_keys_elisions_and_search_tools() {
    let policy = CompactionPolicy::default();
    let body = format!(
        "[src/a.rs#CAFE] (lines 1-50 of 120)\n{}",
        "1:let x = 1;\n".repeat(30)
    );
    let mut r2 = read_result("c2", "/w/src/a.rs:1-50#CAFE", &body);
    r2.append_notice("[budget] keep this notice");
    let grep_body = "crates/harness/src/turn.rs:42: match\n".repeat(12);
    let nodes = vec![
        msg_node("1", read_result("c1", "/w/src/a.rs:1-50#CAFE", &body)),
        msg_node("2", r2),
        // Legacy key without `#TAG` must NOT dedup.
        msg_node("3", read_result("c3", "/w/src/legacy.rs:1-50", &body)),
        msg_node("4", read_result("c4", "/w/src/legacy.rs:1-50", &body)),
        // Search tools (`grep`/`glob`/`find`) dedup by exact content above threshold.
        msg_node("5", Msg::tool_result("g1", "grep", &grep_body)),
        msg_node("6", Msg::tool_result("g2", "grep", &grep_body)),
    ];
    let proj = project_branch(&nodes, &policy);
    // First tagged read stays verbatim; second preserves `[path#TAG] (lines ...)` and notice.
    assert_eq!(proj.messages[0].content, body);
    assert!(
        proj.messages[1]
            .content
            .starts_with("[src/a.rs#CAFE] (lines 1-50 of 120)\n")
    );
    assert!(
        proj.messages[1]
            .content
            .contains("identical to earlier read `c1`")
    );
    assert_eq!(
        proj.messages[1].notice.as_deref(),
        Some("[budget] keep this notice")
    );
    // Legacy keys untouched.
    assert_eq!(proj.messages[2].content, body);
    assert_eq!(proj.messages[3].content, body);
    // Grep deduped forward-only.
    assert_eq!(proj.messages[4].content, grep_body);
    assert!(
        proj.messages[5]
            .content
            .contains("identical to earlier `grep` call `g1`")
    );

    // If an overlay elides read #1, read #2 must stay FULL (dedup never points to an elided read).
    let mut with_elision = vec![
        msg_node("1", read_result("c1", "/w/src/a.rs:1-50#CAFE", &body)),
        msg_node("2", read_result("c2", "/w/src/a.rs:1-50#CAFE", &body)),
        msg_node("3", read_result("c3", "/w/src/a.rs:1-50#CAFE", &body)),
    ];
    with_elision.push(node(
        "ov",
        DagPayload::Summary {
            covers_node_id: "1".into(),
            text: "shook 1".into(),
            method: Some("shake".into()),
            preserve: Some(json!({
                "elisions": {"1": "[Uneventful result elided]"},
                "call_elisions": {"c1": "[Uneventful result elided]"},
            })),
        },
    ));
    let after = project_branch(&with_elision, &policy);
    assert_eq!(after.messages[0].content, "[Uneventful result elided]");
    assert_eq!(
        after.messages[1].content, body,
        "dedup must never point to an elided read"
    );
    assert!(
        after.messages[2].content.contains("earlier read `c2`"),
        "later read dedups against the live read c2"
    );
}

#[test]
fn tier2_overlay_counts_turns_by_turn_id_not_user_role() {
    let policy = CompactionPolicy {
        keep_recent_turns: 2,
        old_tool_cap_bytes: 200,
        supersede_threshold_pct: 15,
        ..CompactionPolicy::default()
    };
    let big = "z".repeat(4000);
    // Single turn `t1` with 5 user/steer messages: counts as 1 turn, so Tier 2 must NOT cap.
    let single_turn = vec![
        turn_msg_node("1", "t1", Msg::user("start")),
        turn_msg_node("2", "t1", Msg::tool_result("c1", "bash", &big)),
        turn_msg_node("3", "t1", Msg::user("[steer] s1")),
        turn_msg_node("4", "t1", Msg::user("[steer] s2")),
        turn_msg_node("5", "t1", Msg::user("[steer] s3")),
        turn_msg_node("6", "t1", Msg::assistant("done")),
    ];
    assert!(
        plan_projection_overlay(&single_turn, &policy).is_none(),
        "steers sharing turn_id must not advance Tier 2 window"
    );

    // Three distinct turn_ids (> keep_recent_turns = 2): turn `t1`'s oversized tool is capped.
    let multi_turn = vec![
        turn_msg_node("1", "t1", Msg::user("turn 1")),
        turn_msg_node("2", "t1", Msg::tool_result("c1", "bash", &big)),
        turn_msg_node("3", "t1", Msg::assistant("a1")),
        turn_msg_node("4", "t2", Msg::user("turn 2")),
        turn_msg_node("5", "t2", Msg::assistant("a2")),
        turn_msg_node("6", "t3", Msg::user("turn 3")),
        turn_msg_node("7", "t3", Msg::assistant("a3")),
    ];
    let plan = plan_projection_overlay(&multi_turn, &policy).expect("tier 2 overlay planned");
    assert!(plan.elisions.contains_key("2"));
    assert!(plan.elisions["2"].contains("[compacted "));
}
