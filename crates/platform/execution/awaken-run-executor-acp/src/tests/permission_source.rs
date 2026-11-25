//! The original exact ACP permission wire fixture, shared without duplicating
//! its process/session/load/cancellation driver or moving its existing cases.
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PermissionReviewChange {
    Same,
    Path,
    Content,
    Location,
    Kind,
    Title,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PermissionPresentation {
    /// Original nonnull raw-only input, captured as explicitly reported data.
    RawOnly,
    /// Neither a reported input nor typed details are supplied.
    NoInput,
    /// Explicit controlled detailed presentation, not vendor-client parity.
    Text,
    Diff(PermissionReviewChange),
}

pub(super) struct PermissionSource {
    pub(super) presentation: PermissionPresentation,
    pub(super) omit_notifications: bool,
    pub(super) changed: bool,
    pub(super) settling_sibling: bool,
    pub(super) tool_name: &'static str,
    pub(super) opens: AtomicUsize,
    pub(super) permission_replies: Arc<Mutex<Vec<String>>>,
    pub(super) resumed_prompts: Arc<Mutex<Vec<String>>>,
    pub(super) permission_events: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl AgentChannelSource for PermissionSource {
    fn check_tool_narrowing(
        &self,
        narrowing: &awaken_runtime_contract::permission::ToolCapabilityNarrowing,
    ) -> std::result::Result<(), OpenError> {
        crate::opaque_tool_narrowing(narrowing)
    }

    async fn open(
        &self,
        _activation: &RunActivation,
        _context: &RuntimeRunContext,
        _door: ChannelOpenDoor,
    ) -> std::result::Result<AgentSession, OpenError> {
        let tool_name = self.tool_name;
        let presentation = self.presentation;
        let omit_notifications = self.omit_notifications;
        let review_change = match presentation {
            PermissionPresentation::Diff(change) => Some(change),
            _ => None,
        };
        let null_input = review_change.is_some() || presentation == PermissionPresentation::NoInput;
        let settling_sibling = self.settling_sibling;
        let attempt = self.opens.fetch_add(1, Ordering::SeqCst);
        let changed = self.changed && attempt > 0;
        let wire_id = if attempt == 0 {
            "tool-1"
        } else if changed && attempt > 1 {
            "tool-3"
        } else {
            "tool-2"
        };
        let arguments = if null_input {
            serde_json::Value::Null
        } else {
            serde_json::json!({"cmd": if changed { "echo changed" } else { "echo ok" }})
        };
        let replies = self.permission_replies.clone();
        let prompts = self.resumed_prompts.clone();
        let events = self.permission_events.clone();
        let (ours, theirs) = tokio::io::duplex(8192);
        tokio::spawn(async move {
            let mut lines = BufReader::new(theirs);
            let mut line = String::new();
            loop {
                line.clear();
                if lines.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let message: serde_json::Value =
                    serde_json::from_str(line.trim()).expect("client JSON-RPC");
                let id = message.get("id").and_then(serde_json::Value::as_u64);
                let output = lines.get_mut();
                match id {
                    Some(1) => {
                        output.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1,\"agentCapabilities\":{\"loadSession\":true}}}\n").await.unwrap();
                        output.flush().await.unwrap();
                    }
                    Some(2) => {
                        let loading = message.get("method").and_then(serde_json::Value::as_str)
                            == Some("session/load");
                        if attempt > 0 {
                            assert!(loading, "replacement resumes the committed ACP session");
                        }
                        let response: &[u8] = if loading {
                            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\n"
                        } else {
                            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"sessionId\":\"permission-session\"}}\n"
                        };
                        output.write_all(response).await.unwrap();
                        output.flush().await.unwrap();
                    }
                    Some(3) => {
                        if attempt > 0 {
                            let prompt = message
                                .pointer("/params/prompt/0/content/text")
                                .or_else(|| message.pointer("/params/prompt/0/text"))
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            prompts.lock().unwrap().push(prompt);
                        }
                        // AR0 Claude streams {} before asking with complete
                        // arguments. The Await commit must refine this same
                        // occurrence, with the exact policy input and ticket.
                        if attempt == 0 && !omit_notifications {
                            let initial = serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"permission-session","update":{"sessionUpdate":"tool_call","toolCallId":"tool-1","title":tool_name,"rawInput":if null_input { serde_json::Value::Null } else { serde_json::json!({}) }}}});
                            output
                                .write_all(format!("{initial}\n").as_bytes())
                                .await
                                .unwrap();
                        }
                        if attempt > 0 && !omit_notifications {
                            // AR4 actual SDK emits a new placeholder and then
                            // rawInput progress before the regenerated ask.
                            for update in [
                                serde_json::json!({"sessionUpdate":"tool_call","toolCallId":wire_id,"title":tool_name,"rawInput":if null_input { serde_json::Value::Null } else { serde_json::json!({}) }}),
                                serde_json::json!({"sessionUpdate":"tool_call_update","toolCallId":wire_id,"rawInput":arguments}),
                            ] {
                                let frame = serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"permission-session","update":update}});
                                output
                                    .write_all(format!("{frame}\n").as_bytes())
                                    .await
                                    .unwrap();
                            }
                        }
                        if attempt == 0 && settling_sibling {
                            let sibling = serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"permission-session",
                                "update":{"sessionUpdate":"tool_call","toolCallId":"sibling-read","title":"mcp__awaken_session__read","rawInput":{"file_path":"/workspace/.skills/example/SKILL.md"}}}});
                            output
                                .write_all(format!("{sibling}\n").as_bytes())
                                .await
                                .unwrap();
                        }
                        // One wire request builder owns original/exact/changed
                        // cases; only call identity and input vary.
                        let mut permission = serde_json::json!({"jsonrpc":"2.0","id":42,"method":"session/request_permission","params":{
                            "sessionId":"permission-session", "toolCall":{"toolCallId":wire_id,"title":tool_name,"rawInput":arguments,"content":[{"type":"content","content":{"type":"text","text":"Exact proposed operation"}}]},
                            "options":[{"optionId":"allow","name":"Allow","kind":"allow_once"},{"optionId":"reject","name":"Reject","kind":"reject_once"}]
                        }});
                        if matches!(
                            presentation,
                            PermissionPresentation::RawOnly | PermissionPresentation::NoInput
                        ) {
                            permission
                                .pointer_mut("/params/toolCall")
                                .unwrap()
                                .as_object_mut()
                                .unwrap()
                                .remove("content");
                        }
                        if presentation == PermissionPresentation::NoInput {
                            permission
                                .pointer_mut("/params/toolCall")
                                .unwrap()
                                .as_object_mut()
                                .unwrap()
                                .remove("rawInput");
                        }
                        if let Some(change) = review_change {
                            let changed_review = attempt > 0;
                            let call = permission.pointer_mut("/params/toolCall").unwrap();
                            call.as_object_mut().unwrap().remove("rawInput");
                            call["kind"] =
                                if changed_review && change == PermissionReviewChange::Kind {
                                    "execute"
                                } else {
                                    "edit"
                                }
                                .into();
                            call["title"] =
                                if changed_review && change == PermissionReviewChange::Title {
                                    "Agent's changed description"
                                } else {
                                    tool_name
                                }
                                .into();
                            call["content"] = serde_json::json!([{"type":"diff", "path":if changed_review && change == PermissionReviewChange::Path { "/target/B" } else { "/target/A" },
                                "oldText":"before", "newText":if changed_review && change == PermissionReviewChange::Content { "changed B" } else { "original A" }}]);
                            call["locations"] = serde_json::json!([{"path":"/target/A", "line":if changed_review && change == PermissionReviewChange::Location { 2 } else { 1 }}]);
                        }
                        output
                            .write_all(format!("{permission}\n").as_bytes())
                            .await
                            .unwrap();
                        output.flush().await.unwrap();
                        line.clear();
                        lines.read_line(&mut line).await.unwrap();
                        replies.lock().unwrap().push(line.trim().to_string());
                        events.notify_one();
                        if attempt == 0 || (changed && attempt == 1) {
                            if settling_sibling {
                                line.clear();
                                lines.read_line(&mut line).await.unwrap();
                                assert!(line.contains("session/cancel"));
                                let sibling = serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"permission-session",
                                    "update":{"sessionUpdate":"tool_call_update","toolCallId":"sibling-read","status":"completed",
                                    "content":[{"type":"content","content":{"type":"text","text":"# Exact Skill bytes"}}]}}});
                                let output = lines.get_mut();
                                output
                                    .write_all(format!("{sibling}\n").as_bytes())
                                    .await
                                    .unwrap();
                                output.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"stopReason\":\"cancelled\"}}\n").await.unwrap();
                                output.flush().await.unwrap();
                            }
                            return;
                        }
                        let rejected = line.contains("reject") || line.contains("cancelled");
                        let terminal = serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"permission-session","update":{
                            "sessionUpdate":"tool_call_update", "toolCallId":wire_id,
                            "status":if rejected {"failed"} else {"completed"},
                            "content":[{"type":"content","content":{"type":"text","text":if rejected {"denied"} else {"ok"}}}]
                        }}});
                        let output = lines.get_mut();
                        output
                            .write_all(format!("{terminal}\n").as_bytes())
                            .await
                            .unwrap();
                        output.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"permission-session\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{\"type\":\"text\",\"text\":\"continued\"}}}}\n").await.unwrap();
                        output.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"stopReason\":\"end_turn\"}}\n").await.unwrap();
                        output.flush().await.unwrap();
                        return;
                    }
                    _ => return,
                }
            }
        });
        Ok(fixture_session(
            Box::new(ours),
            Arc::new(FakeProcess),
            Codec::Acp,
            None,
        ))
    }
}
