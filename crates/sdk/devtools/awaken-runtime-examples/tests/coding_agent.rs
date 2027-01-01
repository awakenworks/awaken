//! Offline smoke test for the coding agent: a scripted model reads a real file,
//! edits it, and the edit awaits for approval before it runs. Proves the agent
//! actually mutates code and that the permission gate (ADR-0030) gates mutations
//! — no network, no API key.
#![cfg(feature = "coding-agent")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use awaken_agent_contract::agent::awaiting::AwaitReason;
use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::Role;
use awaken_ext_builtin_tools::HandToolContext;
use awaken_runtime_examples::coding_agent::{
    Approval, CodingSession, ScriptedCoder, build_runtime, coding_config,
};

struct TestTempDir(std::path::PathBuf);

impl TestTempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let pid = std::process::id();
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let rand = std::hash::BuildHasher::hash_one(
            &std::collections::hash_map::RandomState::new(),
            (pid, seq, nanos),
        );
        let path = std::env::temp_dir().join(format!("{prefix}_{pid}_{nanos}_{seq}_{rand:08x}"));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn agent_reads_then_edits_a_file_after_approval() {
    // Cause/effect graph: C1 the scripted turn requests one Sandbox-target edit,
    // C2 the Session owns an explicit Hand executor, C3 approval is Allow.
    // Effects: E1 read runs without a prompt, E2 edit prompts once and mutates,
    // E3 both tool results and the terminal reply commit. Decision-table R1:
    // C1,C2,C3 -> E1,E2,E3. (Missing C2 is covered by the runtime's
    // Sandbox-without-executor fail-closed rule; CodingSession guarantees C2.)
    // A real file in a temp dir, containing the text the agent will replace.
    let temp = TestTempDir::new("awaken_coding");
    let dir = temp.path();
    let file = dir.join("notes.txt");
    std::fs::write(&file, "status: TODO\n").unwrap();
    let path = file.to_str().unwrap().to_string();

    // Scripted model: read the file, then edit TODO -> DONE, then report.
    let llm = Arc::new(ScriptedCoder::new(path.clone(), "TODO", "DONE"));
    let runtime = build_runtime(llm);
    let session = CodingSession::new_with_hand_context(
        runtime,
        coding_config("scripted-model").expect("model reference is an executable binding"),
        HandToolContext::new(dir),
        awaken_time::system_clock(),
    );

    // Count approval prompts: `read` is allowed (no prompt); `edit` is asked.
    let asked = Arc::new(AtomicUsize::new(0));
    let asked_for = asked.clone();
    let new_messages = session
        .turn("Mark the status done.", move |ticket| {
            asked_for.fetch_add(1, Ordering::SeqCst);
            assert_eq!(ticket.reason(), AwaitReason::ToolPermission);
            assert_eq!(ticket.call_id(), Some("edit-1"));
            Approval::Allow
        })
        .await
        .expect("turn runs");

    // The edit awaiting for approval exactly once (read did not).
    assert_eq!(asked.load(Ordering::SeqCst), 1, "only the edit was asked");

    // The file was actually mutated.
    let after = std::fs::read_to_string(&file).unwrap();
    assert_eq!(after, "status: DONE\n", "the edit was applied");
    assert!(
        new_messages.iter().any(|message| {
            message.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolResult {
                        tool_use_id,
                        is_error: false,
                        ..
                    } if tool_use_id == "edit-1"
                )
            })
        }),
        "a successful resumed edit stays model-visible as success"
    );

    // The committed transcript holds the user turn, the tool results, and the
    // assistant's closing message.
    assert_eq!(new_messages.first().unwrap().role, Role::User);
    assert!(
        new_messages
            .iter()
            .any(|m| m.role == Role::Tool && m.text_content().contains("status: TODO")),
        "the read tool result is committed"
    );
    assert!(
        new_messages
            .iter()
            .any(|m| m.role == Role::Assistant && m.text_content().contains("DONE")),
        "the assistant reported the edit"
    );
}

#[tokio::test]
async fn a_denied_edit_does_not_mutate_the_file() {
    // Same graph as R1 above; decision-table R2: C1,C2,!C3 -> the read may run,
    // exactly one permission decision is committed, and the edit has zero file
    // side effects. This distinguishes denial from an unavailable Hand.
    let temp = TestTempDir::new("awaken_coding_deny");
    let dir = temp.path();
    let file = dir.join("notes.txt");
    std::fs::write(&file, "status: TODO\n").unwrap();
    let path = file.to_str().unwrap().to_string();

    let llm = Arc::new(ScriptedCoder::new(path.clone(), "TODO", "DONE"));
    let runtime = build_runtime(llm);
    let session = CodingSession::new_with_hand_context(
        runtime,
        coding_config("scripted-model").expect("model reference is an executable binding"),
        HandToolContext::new(dir),
        awaken_time::system_clock(),
    );

    let asked = Arc::new(AtomicUsize::new(0));
    let asked_for = asked.clone();
    let new_messages = session
        .turn("Mark the status done.", move |_ticket| {
            asked_for.fetch_add(1, Ordering::SeqCst);
            Approval::Deny
        })
        .await
        .expect("turn runs");

    // Denied: the file is untouched.
    assert_eq!(asked.load(Ordering::SeqCst), 1, "only the edit was asked");
    let after = std::fs::read_to_string(&file).unwrap();
    assert_eq!(
        after, "status: TODO\n",
        "a denied edit leaves the file alone"
    );
    assert!(
        new_messages.iter().any(|message| {
            message.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolResult {
                        tool_use_id,
                        is_error: true,
                        ..
                    } if tool_use_id == "edit-1"
                )
            })
        }),
        "a denied resumed edit stays model-visible as an error"
    );
}
