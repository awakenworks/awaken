// @formal entrypoint ui_stream.terminal_projection_is_exact_fail_closed_and_absorbing
//! Project a committed step into AG-UI events. The step fold is shared
//! (`awaken_agent_contract::event`); this module owns the AG-UI *transcoder* —
//! the `Fact -> AgUiEvent` mapping. The encoder is per-stream: it holds the
//! thread/run ids and mints tool-result message ids, so it is stateful `&mut self`.

use std::collections::BTreeMap;

use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::{Message, Role};
use awaken_agent_contract::event::{
    Delta, Fact, HistorySink, StreamTerminalDecision, StreamTerminalKind, ToolUseRef, Transcoder,
    decide_stream_terminal, fold_history, fold_messages,
};
use awaken_runtime_contract::runs::{StepOutcome, blocks_text};
use serde_json::{Value, json};

use crate::types::AgUiEvent;

/// The AG-UI transcoder: the one per-protocol adapter for both tiers (ADR-0058
/// Axis 9). `fact()` projects committed whole-units (`RUN_STARTED`/`RUN_FINISHED`,
/// `TOOL_CALL_END`, `TOOL_CALL_RESULT`); `delta()` projects live increments
/// (`TEXT_MESSAGE_*`, `TOOL_CALL_START`/`TOOL_CALL_ARGS`) as the run streams. It
/// holds the stream's thread/run ids and mints tool-result message ids, plus the
/// live-prefix bookkeeping (`open_text`, `open_reasoning`, sequences, `tools`).
pub struct AgUiEncoder {
    thread_id: String,
    run_id: String,
    tool_result_seq: u64,
    /// `RUN_STARTED` already emitted (idempotent on a repeated `RunStarted`).
    started: bool,
    /// A terminal wire frame was emitted. Terminal state is absorbing.
    terminal_emitted: bool,
    /// Assistant text has actually been projected live. Non-visible reasoning
    /// deltas do not set this flag and therefore cannot suppress committed text.
    streamed_text: bool,
    /// The id of the open live text message, if a text run is currently streaming.
    open_text: Option<String>,
    text_seq: usize,
    /// The private reasoning phase currently announced to AG-UI. Reasoning
    /// bytes stay private; only a balanced start/end lifecycle is projected.
    open_reasoning: Option<String>,
    reasoning_seq: usize,
    /// Call ids that emitted `TOOL_CALL_START` live, with the exact visible
    /// prefix used to reconcile the committed name/arguments at completion.
    tools: BTreeMap<String, (String, String)>,
}

impl AgUiEncoder {
    pub fn new(thread_id: impl Into<String>, run_id: impl Into<String>) -> Self {
        Self {
            thread_id: thread_id.into(),
            run_id: run_id.into(),
            tool_result_seq: 0,
            started: false,
            terminal_emitted: false,
            streamed_text: false,
            open_text: None,
            text_seq: 0,
            open_reasoning: None,
            reasoning_seq: 0,
            tools: BTreeMap::new(),
        }
    }

    fn close_text(&mut self) -> Vec<AgUiEvent> {
        match self.open_text.take() {
            Some(message_id) => vec![AgUiEvent::TextMessageEnd { message_id }],
            None => Vec::new(),
        }
    }

    fn close_reasoning(&mut self) -> Vec<AgUiEvent> {
        match self.open_reasoning.take() {
            Some(message_id) => vec![AgUiEvent::ReasoningEnd { message_id }],
            None => Vec::new(),
        }
    }

    fn project_terminal(
        &mut self,
        requested: StreamTerminalKind,
        reconciliation_exact: bool,
        failure: Option<(String, String)>,
    ) -> Vec<AgUiEvent> {
        let StreamTerminalDecision::Emit(kind) = decide_stream_terminal(
            self.started,
            self.terminal_emitted,
            reconciliation_exact,
            requested,
        ) else {
            return Vec::new();
        };
        self.terminal_emitted = true;
        match ag_ui_terminal_class(kind) {
            AgUiTerminalClass::Finished => vec![AgUiEvent::RunFinished {
                thread_id: self.thread_id.clone(),
                run_id: self.run_id.clone(),
            }],
            AgUiTerminalClass::Error => {
                let (code, message) = failure.unwrap_or_else(|| {
                    (
                        "stream_reconciliation_failed".to_string(),
                        "live stream does not match the committed outcome".to_string(),
                    )
                });
                vec![AgUiEvent::RunError {
                    message,
                    code: Some(code),
                }]
            }
        }
    }

    /// Reconcile the live prefix with the authoritative committed outcome using
    /// this same encoder state. This is the only completion path: a committed
    /// tool absent from the prefix gets a full bracket, a live tool gets only its
    /// missing args suffix plus END, and a live-only tool is still closed.
    pub fn complete(&mut self, outcome: &StepOutcome) -> Vec<AgUiEvent> {
        if self.terminal_emitted {
            return Vec::new();
        }
        let pending = outcome
            .pending()
            .map(|pending| (pending.tool_use_id.as_str(), pending.client_executed));
        let events = fold_messages(&outcome.new_messages, pending);
        let mut output = self.fact(&Fact::RunStarted);
        output.extend(self.close_reasoning());
        output.extend(self.close_text());
        let mut mismatch = None;

        for event in &events {
            match event {
                Fact::AssistantMessage { .. } if self.streamed_text => {}
                Fact::ToolCall {
                    id, name, input, ..
                } => {
                    if let Some((live_name, live_args)) = self.tools.remove(id) {
                        let committed_args = input.to_string();
                        if live_name != *name || !committed_args.starts_with(&live_args) {
                            mismatch = Some(format!(
                                "tool `{id}` live prefix does not match committed input"
                            ));
                        } else if let Some(suffix) = committed_args.strip_prefix(&live_args)
                            && !suffix.is_empty()
                        {
                            output.push(AgUiEvent::ToolCallArgs {
                                tool_call_id: id.clone(),
                                delta: suffix.to_string(),
                            });
                        }
                        output.push(AgUiEvent::ToolCallEnd {
                            tool_call_id: id.clone(),
                        });
                    } else {
                        output.extend(self.fact(event));
                    }
                }
                _ => output.extend(self.fact(event)),
            }
        }

        for (tool_call_id, _) in std::mem::take(&mut self.tools) {
            output.push(AgUiEvent::ToolCallEnd { tool_call_id });
        }
        let terminal = outcome.terminal_event();
        let requested = terminal_kind(&terminal);
        let reconciliation_exact = mismatch.is_none();
        let failure = mismatch
            .map(|message| ("stream_reconciliation_failed".to_string(), message))
            .or_else(|| terminal_failure(&terminal));
        output.extend(self.project_terminal(requested, reconciliation_exact, failure));
        output
    }

    /// Close a failed live turn without leaving text or tool brackets open.
    pub fn fail(&mut self, message: impl Into<String>) -> Vec<AgUiEvent> {
        self.fail_with_code("stream_failed", message)
    }

    /// Preserve the application classification separately from the human
    /// message in AG-UI's optional `RUN_ERROR.code` field.
    pub fn fail_with_code(
        &mut self,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Vec<AgUiEvent> {
        if self.terminal_emitted {
            return Vec::new();
        }
        let mut output = self.fact(&Fact::RunStarted);
        output.extend(self.close_reasoning());
        output.extend(self.close_text());
        for (tool_call_id, _) in std::mem::take(&mut self.tools) {
            output.push(AgUiEvent::ToolCallEnd { tool_call_id });
        }
        output.extend(self.project_terminal(
            StreamTerminalKind::Failed,
            true,
            Some((code.into(), message.into())),
        ));
        output
    }
}

impl Transcoder for AgUiEncoder {
    type Output = AgUiEvent;

    fn fact(&mut self, event: &Fact) -> Vec<AgUiEvent> {
        if self.terminal_emitted
            && !matches!(
                event,
                Fact::Awaiting { .. } | Fact::RunFinished { .. } | Fact::RunFailed { .. }
            )
        {
            return Vec::new();
        }
        match event {
            Fact::RunStarted => {
                if self.started {
                    Vec::new()
                } else {
                    self.started = true;
                    vec![AgUiEvent::RunStarted {
                        thread_id: self.thread_id.clone(),
                        run_id: self.run_id.clone(),
                    }]
                }
            }
            Fact::AssistantMessage { id, content } => {
                let text = blocks_text(content);
                if text.is_empty() {
                    Vec::new()
                } else {
                    vec![
                        AgUiEvent::TextMessageStart {
                            message_id: id.clone(),
                            role: "assistant".to_string(),
                        },
                        AgUiEvent::TextMessageContent {
                            message_id: id.clone(),
                            delta: text,
                        },
                        AgUiEvent::TextMessageEnd {
                            message_id: id.clone(),
                        },
                    ]
                }
            }
            Fact::ToolCall {
                id, name, input, ..
            } => vec![
                AgUiEvent::ToolCallStart {
                    tool_call_id: id.clone(),
                    tool_call_name: name.clone(),
                },
                AgUiEvent::ToolCallArgs {
                    tool_call_id: id.clone(),
                    delta: input.to_string(),
                },
                AgUiEvent::ToolCallEnd {
                    tool_call_id: id.clone(),
                },
            ],
            Fact::ToolResult { id, content, .. } => {
                let message_id = format!("{}-tr-{}", self.run_id, self.tool_result_seq);
                self.tool_result_seq += 1;
                vec![AgUiEvent::ToolCallResult {
                    message_id,
                    tool_call_id: id.clone(),
                    content: blocks_text(content),
                }]
            }
            Fact::Awaiting { .. } => {
                self.project_terminal(StreamTerminalKind::Awaiting, true, None)
            }
            Fact::RunFinished { .. } => {
                self.project_terminal(StreamTerminalKind::Finished, true, None)
            }
            // AG-UI runs end with either RUN_FINISHED or RUN_ERROR; preserve
            // the machine classification separately from its human message.
            Fact::RunFailed { code, message } => self.project_terminal(
                StreamTerminalKind::Failed,
                true,
                Some((code.clone(), message.clone())),
            ),
            // An internal continuation-guard round is not an AG-UI wire frame; the
            // committed fold never emits it into this stream.
            // A committed presence marker cannot reconstruct a live phase, so
            // replay stays content-only; live ReasoningDelta owns START/END.
            Fact::Continuation { .. } | Fact::AssistantThinking => Vec::new(),
        }
    }

    fn delta(&mut self, delta: &Delta) -> Vec<AgUiEvent> {
        if self.terminal_emitted {
            return Vec::new();
        }
        match delta {
            Delta::TextDelta { delta } => {
                self.streamed_text = true;
                let mut out = self.close_reasoning();
                let id = match &self.open_text {
                    Some(id) => id.clone(),
                    None => {
                        let id = format!("{}-msg-{}", self.run_id, self.text_seq);
                        self.text_seq += 1;
                        self.open_text = Some(id.clone());
                        out.push(AgUiEvent::TextMessageStart {
                            message_id: id.clone(),
                            role: "assistant".to_string(),
                        });
                        id
                    }
                };
                out.push(AgUiEvent::TextMessageContent {
                    message_id: id,
                    delta: delta.clone(),
                });
                out
            }
            Delta::ToolCallDelta {
                id,
                name,
                args_delta,
            } => {
                let mut out = self.close_reasoning();
                out.extend(self.close_text());
                if !self.tools.contains_key(id) {
                    self.tools.insert(id.clone(), (name.clone(), String::new()));
                    out.push(AgUiEvent::ToolCallStart {
                        tool_call_id: id.clone(),
                        tool_call_name: name.clone(),
                    });
                }
                if !args_delta.is_empty() {
                    if let Some((_, accumulated)) = self.tools.get_mut(id) {
                        accumulated.push_str(args_delta);
                    }
                    out.push(AgUiEvent::ToolCallArgs {
                        tool_call_id: id.clone(),
                        delta: args_delta.clone(),
                    });
                }
                out
            }
            // Announce a bounded phase without exposing private reasoning bytes.
            // Its id has a distinct namespace from every text message id.
            Delta::ReasoningDelta { .. } => {
                let mut out = self.close_text();
                if self.open_reasoning.is_none() {
                    let message_id = format!("{}-reasoning-{}", self.run_id, self.reasoning_seq);
                    self.reasoning_seq += 1;
                    self.open_reasoning = Some(message_id.clone());
                    out.push(AgUiEvent::ReasoningStart { message_id });
                }
                out
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgUiTerminalClass {
    Finished,
    Error,
}

const fn ag_ui_terminal_class(kind: StreamTerminalKind) -> AgUiTerminalClass {
    match kind {
        StreamTerminalKind::Awaiting | StreamTerminalKind::Finished => AgUiTerminalClass::Finished,
        StreamTerminalKind::Failed => AgUiTerminalClass::Error,
    }
}

fn terminal_kind(fact: &Fact) -> StreamTerminalKind {
    match fact {
        Fact::Awaiting { .. } => StreamTerminalKind::Awaiting,
        Fact::RunFinished { .. } => StreamTerminalKind::Finished,
        Fact::RunFailed { .. } => StreamTerminalKind::Failed,
        _ => unreachable!("only terminal facts reach terminal projection"),
    }
}

fn terminal_failure(fact: &Fact) -> Option<(String, String)> {
    match fact {
        Fact::RunFailed { code, message } => Some((code.clone(), message.clone())),
        _ => None,
    }
}

/// Project one committed step into an ordered AG-UI event stream (`RUN_STARTED` …
/// `RUN_FINISHED`).
pub fn encode_step(outcome: &StepOutcome, thread_id: &str, run_id: &str) -> Vec<AgUiEvent> {
    AgUiEncoder::new(thread_id, run_id).complete(outcome)
}

/// Project committed thread history into the AG-UI message shape — the read-model
/// counterpart to the streaming transcoder. AG-UI is client-forward (the client
/// replays history in each `RunAgentInput`), so a client that lost its state
/// rehydrates from this server-persisted list. Each message is
/// `{ id, role, content, ... }`, matching the AG-UI SDK `Message` union: an
/// assistant turn carries any `toolCalls` (OpenAI-style, `arguments` a JSON
/// string); a tool result becomes its own `role:"tool"` message keyed by the
/// `toolCallId` it answers. Empty messages (no text, no tool call) are dropped, as
/// the streaming encoder drops them.
pub fn encode_history(messages: &[Message]) -> Vec<Value> {
    let mut sink = AgUiHistorySink::default();
    fold_history(messages, &mut sink);
    sink.encoded
}

/// The AG-UI read-model strategy: a user/system/assistant message becomes
/// `{ id, role, content, toolCalls? }`; a tool result becomes its own standalone
/// `role:"tool"` message keyed by the `toolCallId` it answers.
#[derive(Default)]
struct AgUiHistorySink {
    encoded: Vec<Value>,
}

impl HistorySink for AgUiHistorySink {
    fn user_or_system(&mut self, id: &str, role: Role, content: &[ContentBlock]) {
        let role = if role == Role::User { "user" } else { "system" };
        self.encoded
            .push(json!({ "id": id, "role": role, "content": blocks_text(content) }));
    }

    fn assistant(&mut self, id: &str, content: &[ContentBlock], tools: &[ToolUseRef<'_>]) {
        let tool_calls: Vec<Value> = tools
            .iter()
            .map(|tool| {
                json!({
                    "id": tool.id,
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "arguments": serde_json::to_string(tool.input).unwrap_or_default(),
                    },
                })
            })
            .collect();
        let mut msg = serde_json::Map::new();
        msg.insert("id".into(), json!(id));
        msg.insert("role".into(), json!("assistant"));
        msg.insert("content".into(), json!(blocks_text(content)));
        if !tool_calls.is_empty() {
            msg.insert("toolCalls".into(), Value::Array(tool_calls));
        }
        self.encoded.push(Value::Object(msg));
    }

    fn tool_result(
        &mut self,
        message_id: &str,
        sub: usize,
        tool_use_id: &str,
        content: &[ContentBlock],
    ) {
        // A neutral tool message may bundle several results; each becomes its own
        // AG-UI ToolMessage. The first reuses the message id; extras suffix it so
        // ids stay unique.
        let id = if sub == 0 {
            message_id.to_string()
        } else {
            format!("{message_id}-{sub}")
        };
        self.encoded.push(json!({
            "id": id,
            "role": "tool",
            "content": blocks_text(content),
            "toolCallId": tool_use_id,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_agent_contract::agent::content::ContentBlock;
    use awaken_agent_contract::agent::message::{Id, Message, Role};
    use awaken_agent_contract::agent::run::{EndCause, Failure};
    use awaken_runtime_contract::runs::Pending;
    use serde_json::json;

    #[test]
    fn terminal_failure_surfaces_run_error() {
        // Causes: the fixtures below establish `terminal failure` with the concrete inputs, state,
        // dependencies, and failure triggers used by this case.
        // Effects: the observable result `surfaces run error` and every asserted state transition
        // or side effect must hold.
        // Constraints/invariants: this adapter owns only its public wire mapping; the shared
        // neutral Runtime and committed facts remain the single execution authority.
        // Decision rule: evaluate every labeled cause partition in this test; each matching rule
        // selects only its stated effect and preserves the authority constraint.
        // Cause/effect rule F1: a committed inference failure maps to RUN_ERROR
        // and never also maps to RUN_FINISHED.
        let outcome = StepOutcome::ended(
            Vec::new(),
            EndCause::Error(Failure::Inference {
                code: "inference_failed".into(),
                message: "upstream is down".into(),
                retry_after_secs: None,
            }),
        );
        let step = encode_step(&outcome, "t1", "r1");
        assert!(
            step.iter().any(|e| matches!(e, AgUiEvent::RunError { .. })),
            "RUN_ERROR: {step:?}"
        );
        assert!(
            !step
                .iter()
                .any(|e| matches!(e, AgUiEvent::RunFinished { .. })),
            "a failed run does not also RUN_FINISHED: {step:?}",
        );
        let mut encoder = AgUiEncoder::new("t1", "r1");
        encoder.fact(&Fact::RunStarted);
        let close = encoder.complete(&outcome);
        assert!(
            close
                .iter()
                .any(|e| matches!(e, AgUiEvent::RunError { .. })),
            "close RUN_ERROR: {close:?}"
        );
    }

    #[test]
    fn reasoning_uses_a_private_balanced_phase_separate_from_text_and_tools() {
        /* Reasoning transition decision table. Causes: C1 first reasoning
         * delta; C2 later reasoning delta in the same phase; C3 public text;
         * C4 a later reasoning phase; C5 tool delta. Effects: E1 one
         * REASONING_START with a reasoning-only id; E2 no reasoning content;
         * E3 REASONING_END before text/tool; E4 text has a different id; E5
         * text closes before a new reasoning phase. Rules: R1 C1=>E1+E2;
         * R2 C1+C2=>no duplicate start+E2; R3 C1+C3=>E3+E4; R4
         * C3+C4=>E5+E1; R5 C4+C5=>E3 before TOOL_CALL_START. */
        let mut enc = AgUiEncoder::new("t1", "r1");
        let mut out = enc.delta(&Delta::ReasoningDelta {
            delta: "private-one".into(),
        });
        out.extend(enc.delta(&Delta::ReasoningDelta {
            delta: "private-two".into(),
        }));
        out.extend(enc.delta(&Delta::TextDelta {
            delta: "answer".into(),
        }));
        assert_eq!(
            out,
            vec![
                AgUiEvent::ReasoningStart {
                    message_id: "r1-reasoning-0".into(),
                },
                AgUiEvent::ReasoningEnd {
                    message_id: "r1-reasoning-0".into(),
                },
                AgUiEvent::TextMessageStart {
                    message_id: "r1-msg-0".into(),
                    role: "assistant".into(),
                },
                AgUiEvent::TextMessageContent {
                    message_id: "r1-msg-0".into(),
                    delta: "answer".into(),
                },
            ]
        );
        assert!(
            !serde_json::to_string(&out).unwrap().contains("private"),
            "private reasoning bytes reached the wire: {out:?}"
        );

        let reopened = enc.delta(&Delta::ReasoningDelta {
            delta: "private-three".into(),
        });
        assert_eq!(
            reopened,
            vec![
                AgUiEvent::TextMessageEnd {
                    message_id: "r1-msg-0".into(),
                },
                AgUiEvent::ReasoningStart {
                    message_id: "r1-reasoning-1".into(),
                },
            ]
        );
        let tool = enc.delta(&Delta::ToolCallDelta {
            id: "call-1".into(),
            name: "read".into(),
            args_delta: "{}".into(),
        });
        assert_eq!(
            tool,
            vec![
                AgUiEvent::ReasoningEnd {
                    message_id: "r1-reasoning-1".into(),
                },
                AgUiEvent::ToolCallStart {
                    tool_call_id: "call-1".into(),
                    tool_call_name: "read".into(),
                },
                AgUiEvent::ToolCallArgs {
                    tool_call_id: "call-1".into(),
                    delta: "{}".into(),
                },
            ]
        );
    }

    /// A continuation-guard round (steering) is an audit lifecycle fact
    /// (`classify().live == false`) — it carries no AG-UI event. Steering stays
    /// observable via the audit projection (`RunEvent::Continuation`), not this
    /// stream. Pins the omission against a future silent leak.
    #[test]
    fn continuation_steering_is_not_projected() {
        let mut enc = AgUiEncoder::new("t1", "r1");
        for steered in [false, true] {
            let out = enc.fact(&Fact::Continuation {
                steered,
                detail: json!({ "reason": "auto_continue" }),
            });
            assert!(out.is_empty(), "steered={steered} projected {out:?}");
        }
    }

    /// Budget exhaustion (`EndCause::MaxSteps` → `RunFinished{exhausted:true}`)
    /// closes an AG-UI run with `RUN_FINISHED`, like a natural end — never
    /// `RUN_ERROR`. Pins that exhaustion is not surfaced as a fault.
    #[test]
    fn an_exhausted_run_finishes_cleanly_not_as_error() {
        // Causes: the fixtures below establish `an exhausted run finishes cleanly not as error`
        // with the concrete inputs, state, dependencies, and failure triggers used by this case.
        // Effects: the observable result `all output, state, side-effect, error, and terminal
        // assertions below hold together` and every asserted state transition or side effect must
        // hold.
        // Constraints/invariants: this adapter owns only its public wire mapping; the shared
        // neutral Runtime and committed facts remain the single execution authority.
        // Coverage rationale: `an exhausted run finishes cleanly not as error` is one independent
        // branch selecting `all output, state, side-effect, error, and terminal assertions below
        // hold together`; a multi-row decision table is not applicable, and sibling tests own
        // alternate causes.
        let outcome = StepOutcome::ended(
            Vec::new(),
            awaken_agent_contract::agent::run::EndCause::MaxSteps,
        );
        let step = encode_step(&outcome, "t1", "r1");
        assert!(
            step.iter()
                .any(|e| matches!(e, AgUiEvent::RunFinished { .. })),
            "RUN_FINISHED: {step:?}",
        );
        assert!(
            !step.iter().any(|e| matches!(e, AgUiEvent::RunError { .. })),
            "an exhausted run is not RUN_ERROR: {step:?}",
        );
    }

    #[test]
    fn plain_turn_brackets_with_run_events() {
        // Causes: the fixtures below establish `plain turn brackets with run events` with the
        // concrete inputs, state, dependencies, and failure triggers used by this case.
        // Effects: the observable result `all output, state, side-effect, error, and terminal
        // assertions below hold together` and every asserted state transition or side effect must
        // hold.
        // Constraints/invariants: this adapter owns only its public wire mapping; the shared
        // neutral Runtime and committed facts remain the single execution authority.
        // Coverage rationale: `plain turn brackets with run events` is one independent branch
        // selecting `all output, state, side-effect, error, and terminal assertions below hold
        // together`; a multi-row decision table is not applicable, and sibling tests own alternate
        // causes.
        let outcome = StepOutcome::ended(
            vec![Message::text(Id("a1".into()), Role::Assistant, "hello")],
            awaken_agent_contract::agent::run::EndCause::NaturalEnd,
        );
        let events = encode_step(&outcome, "t1", "r1");
        assert_eq!(
            events.first(),
            Some(&AgUiEvent::RunStarted {
                thread_id: "t1".into(),
                run_id: "r1".into()
            })
        );
        assert_eq!(
            events.last(),
            Some(&AgUiEvent::RunFinished {
                thread_id: "t1".into(),
                run_id: "r1".into()
            })
        );
        assert!(
            events.iter().any(
                |e| matches!(e, AgUiEvent::TextMessageContent { delta, .. } if delta == "hello")
            )
        );
    }

    #[test]
    fn close_emits_end_and_finish_without_start_or_args() {
        // Causes: the fixtures below establish `close` with the concrete inputs, state,
        // dependencies, and failure triggers used by this case.
        // Effects: the observable result `emits end and finish without start or args` and every
        // asserted state transition or side effect must hold.
        // Constraints/invariants: this adapter owns only its public wire mapping; the shared
        // neutral Runtime and committed facts remain the single execution authority.
        // Coverage rationale: `close` is one independent branch selecting `emits end and finish
        // without start or args`; a multi-row decision table is not applicable, and sibling tests
        // own alternate causes.
        let outcome = StepOutcome::awaiting(
            vec![
                Message::text(Id("a1".into()), Role::Assistant, "reading"),
                Message {
                    id: Id("a2".into()),
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: "c1".into(),
                        name: "read".into(),
                        input: json!({"path": "x"}),
                    }],
                },
            ],
            Some(Pending {
                tool_use_id: "c1".into(),
                name: "read".into(),
                input: json!({"path": "x"}),
                client_executed: true,
            }),
        );
        let mut encoder = AgUiEncoder::new("t1", "r1");
        encoder.fact(&Fact::RunStarted);
        encoder.delta(&Delta::TextDelta {
            delta: "reading".into(),
        });
        encoder.delta(&Delta::ToolCallDelta {
            id: "c1".into(),
            name: "read".into(),
            args_delta: json!({"path": "x"}).to_string(),
        });
        let events = encoder.complete(&outcome);
        // No start/text/args — those were streamed live.
        assert!(events.iter().all(|e| !matches!(
            e,
            AgUiEvent::RunStarted { .. }
                | AgUiEvent::TextMessageStart { .. }
                | AgUiEvent::TextMessageContent { .. }
                | AgUiEvent::ToolCallStart { .. }
                | AgUiEvent::ToolCallArgs { .. }
        )));
        assert!(events.contains(&AgUiEvent::ToolCallEnd {
            tool_call_id: "c1".into(),
        }));
        assert_eq!(
            events.last(),
            Some(&AgUiEvent::RunFinished {
                thread_id: "t1".into(),
                run_id: "r1".into(),
            })
        );
    }

    #[test]
    fn tool_call_emits_start_args_end() {
        // Causes: the fixtures below establish `tool call` with the concrete inputs, state,
        // dependencies, and failure triggers used by this case.
        // Effects: the observable result `emits start args end` and every asserted state transition
        // or side effect must hold.
        // Constraints/invariants: this adapter owns only its public wire mapping; the shared
        // neutral Runtime and committed facts remain the single execution authority.
        // Coverage rationale: `tool call` is one independent branch selecting `emits start args
        // end`; a multi-row decision table is not applicable, and sibling tests own alternate
        // causes.
        let outcome = StepOutcome::awaiting(
            vec![Message {
                id: Id("a1".into()),
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "c1".into(),
                    name: "submit".into(),
                    input: json!({"q": 1}),
                }],
            }],
            Some(Pending {
                tool_use_id: "c1".into(),
                name: "submit".into(),
                input: json!({"q": 1}),
                client_executed: true,
            }),
        );
        let events = encode_step(&outcome, "t1", "r1");
        assert!(events.iter().any(|e| matches!(e, AgUiEvent::ToolCallStart { tool_call_id, tool_call_name } if tool_call_id == "c1" && tool_call_name == "submit")));
        assert!(events.iter().any(
            |e| matches!(e, AgUiEvent::ToolCallArgs { tool_call_id, .. } if tool_call_id == "c1")
        ));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgUiEvent::RunFinished { .. }))
        );
    }

    #[test]
    fn run_failed_transcodes_to_a_run_error() {
        let mut enc = AgUiEncoder::new("t1", "r1");
        enc.fact(&Fact::RunStarted);
        let events = enc.fact(&Fact::RunFailed {
            code: "overloaded".into(),
            message: "try later".into(),
        });
        assert!(matches!(
            events.as_slice(),
            [AgUiEvent::RunError { code: Some(code), message }]
                if code == "overloaded" && message == "try later"
        ));
    }

    #[test]
    fn awaiting_transcodes_to_a_run_finished_not_an_interrupt() {
        // Documents the current shape: an awaiting built-in tool surfaces as a plain
        // RUN_FINISHED (no dedicated RUN_INTERRUPTED event exists in this adapter).
        let mut enc = AgUiEncoder::new("t1", "r1");
        enc.fact(&Fact::RunStarted);
        let events = enc.fact(&Fact::Awaiting {
            pending_tool_use_id: Some("c1".into()),
        });
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgUiEvent::RunFinished { .. }))
        );
    }

    #[test]
    fn terminal_requires_start_and_is_absorbing() {
        let terminal = Fact::RunFinished { exhausted: false };
        let mut enc = AgUiEncoder::new("t1", "r1");
        assert!(
            enc.fact(&terminal).is_empty(),
            "an unstarted stream cannot finish"
        );
        assert_eq!(
            enc.fact(&Fact::RunStarted),
            vec![AgUiEvent::RunStarted {
                thread_id: "t1".into(),
                run_id: "r1".into(),
            }]
        );
        assert!(matches!(
            enc.fact(&terminal).as_slice(),
            [AgUiEvent::RunFinished { .. }]
        ));
        assert!(enc.fact(&terminal).is_empty(), "terminal must not repeat");
        assert!(
            enc.delta(&Delta::TextDelta {
                delta: "late".into()
            })
            .is_empty(),
            "terminal state must not be strengthened by later content"
        );
    }

    #[test]
    fn successive_tool_results_get_distinct_message_ids() {
        let mut enc = AgUiEncoder::new("t1", "r1");
        let first = enc.fact(&Fact::ToolResult {
            id: "c1".into(),
            content: vec![ContentBlock::text("one")],
            is_error: false,
        });
        let second = enc.fact(&Fact::ToolResult {
            id: "c2".into(),
            content: vec![ContentBlock::text("two")],
            is_error: false,
        });
        let id = |evs: &[AgUiEvent]| match &evs[0] {
            AgUiEvent::ToolCallResult { message_id, .. } => message_id.clone(),
            other => panic!("expected a tool-call result, got {other:?}"),
        };
        let a = id(&first);
        let b = id(&second);
        assert_eq!(a, "r1-tr-0");
        assert_eq!(b, "r1-tr-1");
        assert_ne!(a, b, "each tool result must carry a distinct message id");
    }

    #[test]
    fn an_empty_assistant_message_transcodes_to_nothing() {
        let mut enc = AgUiEncoder::new("t1", "r1");
        let events = enc.fact(&Fact::AssistantMessage {
            id: "a1".into(),
            content: vec![],
        });
        assert!(events.is_empty());
    }

    #[test]
    fn an_assistant_message_transcodes_to_a_bracketed_text_message() {
        let mut enc = AgUiEncoder::new("t1", "r1");
        let events = enc.fact(&Fact::AssistantMessage {
            id: "a1".into(),
            content: vec![ContentBlock::text("hello")],
        });
        assert!(matches!(
            events.first(),
            Some(AgUiEvent::TextMessageStart { .. })
        ));
        assert!(matches!(
            events.last(),
            Some(AgUiEvent::TextMessageEnd { .. })
        ));
        assert!(
            events.iter().any(
                |e| matches!(e, AgUiEvent::TextMessageContent { delta, .. } if delta == "hello")
            )
        );
    }

    /// The live-stream text→tool transition: when a tool call begins mid-stream,
    /// `delta()` must first CLOSE the open text run (`close_text()` emits a
    /// `TEXT_MESSAGE_END` for the streaming message) BEFORE opening the tool call
    /// with `TOOL_CALL_START`. Without that close the client would leave a text
    /// message unterminated when the model pivots from prose to a tool call. Pins
    /// the ordering: END for the open text precedes START for the tool.
    #[test]
    fn close_text_emits_text_message_end_on_a_text_to_tool_transition() {
        let mut enc = AgUiEncoder::new("t1", "r1");
        // Open a live text run.
        let opened = enc.delta(&Delta::TextDelta {
            delta: "let me look".into(),
        });
        let text_id = match &opened[0] {
            AgUiEvent::TextMessageStart { message_id, .. } => message_id.clone(),
            other => panic!("expected TEXT_MESSAGE_START, got {other:?}"),
        };
        // Now a tool call arrives: the open text must be ended before the tool starts.
        let transition = enc.delta(&Delta::ToolCallDelta {
            id: "c1".into(),
            name: "read".into(),
            args_delta: String::new(),
        });
        let end = transition
            .iter()
            .position(
                |e| matches!(e, AgUiEvent::TextMessageEnd { message_id } if *message_id == text_id),
            )
            .expect("TEXT_MESSAGE_END for the open text run");
        let start = transition
            .iter()
            .position(|e| matches!(e, AgUiEvent::ToolCallStart { tool_call_id, .. } if tool_call_id == "c1"))
            .expect("TOOL_CALL_START for the new tool call");
        assert!(
            end < start,
            "the open text must END before the tool STARTs: {transition:?}"
        );
        // A second tool delta does not re-close (the text run is already ended).
        let again = enc.delta(&Delta::ToolCallDelta {
            id: "c1".into(),
            name: "read".into(),
            args_delta: "{}".into(),
        });
        assert!(
            again
                .iter()
                .all(|e| !matches!(e, AgUiEvent::TextMessageEnd { .. })),
            "no spurious second TEXT_MESSAGE_END: {again:?}"
        );
    }

    #[test]
    fn a_tool_call_transcodes_to_start_args_end() {
        use awaken_agent_contract::event::ToolDisposition;
        let mut enc = AgUiEncoder::new("t1", "r1");
        let events = enc.fact(&Fact::ToolCall {
            id: "c1".into(),
            name: "read".into(),
            input: json!({ "path": "x" }),
            disposition: ToolDisposition::PendingBuiltin,
        });
        assert!(matches!(events[0], AgUiEvent::ToolCallStart { .. }));
        assert!(matches!(events[1], AgUiEvent::ToolCallArgs { .. }));
        assert!(matches!(events[2], AgUiEvent::ToolCallEnd { .. }));
    }

    #[test]
    fn history_projects_user_and_assistant_to_ag_ui_messages() {
        let messages = vec![
            Message::text(Id("u1".into()), Role::User, "hi there"),
            Message::text(Id("a1".into()), Role::Assistant, "hello back"),
        ];
        let encoded = encode_history(&messages);
        assert_eq!(
            encoded,
            vec![
                json!({ "id": "u1", "role": "user", "content": "hi there" }),
                json!({ "id": "a1", "role": "assistant", "content": "hello back" }),
            ]
        );
    }

    #[test]
    fn history_projects_a_system_message() {
        let messages = vec![Message::text(Id("s1".into()), Role::System, "be terse")];
        let encoded = encode_history(&messages);
        assert_eq!(
            encoded,
            vec![json!({ "id": "s1", "role": "system", "content": "be terse" })]
        );
    }

    #[test]
    fn history_projects_assistant_tool_calls_as_openai_function_calls() {
        let messages = vec![Message {
            id: Id("a1".into()),
            role: Role::Assistant,
            content: vec![
                ContentBlock::text("calling"),
                ContentBlock::ToolUse {
                    id: "c1".into(),
                    name: "read".into(),
                    input: json!({ "path": "x" }),
                },
            ],
        }];
        let encoded = encode_history(&messages);
        assert_eq!(
            encoded,
            vec![json!({
                "id": "a1",
                "role": "assistant",
                "content": "calling",
                "toolCalls": [{
                    "id": "c1",
                    "type": "function",
                    "function": { "name": "read", "arguments": "{\"path\":\"x\"}" },
                }],
            })]
        );
    }

    #[test]
    fn history_projects_a_tool_result_as_a_keyed_tool_message() {
        let messages = vec![Message {
            id: Id("t1".into()),
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "c1".into(),
                content: vec![ContentBlock::text("42")],
                is_error: false,
            }],
        }];
        let encoded = encode_history(&messages);
        assert_eq!(
            encoded,
            vec![json!({ "id": "t1", "role": "tool", "content": "42", "toolCallId": "c1" })]
        );
    }

    #[test]
    fn history_expands_bundled_tool_results_with_distinct_ids() {
        let messages = vec![Message {
            id: Id("t1".into()),
            role: Role::Tool,
            content: vec![
                ContentBlock::ToolResult {
                    tool_use_id: "c1".into(),
                    content: vec![ContentBlock::text("a")],
                    is_error: false,
                },
                ContentBlock::ToolResult {
                    tool_use_id: "c2".into(),
                    content: vec![ContentBlock::text("b")],
                    is_error: false,
                },
            ],
        }];
        let encoded = encode_history(&messages);
        let ids: Vec<&str> = encoded.iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["t1", "t1-1"]);
    }

    #[test]
    fn history_drops_an_empty_message() {
        let messages = vec![
            Message::text(Id("u1".into()), Role::User, ""),
            Message {
                id: Id("a1".into()),
                role: Role::Assistant,
                content: vec![],
            },
        ];
        assert!(encode_history(&messages).is_empty());
    }

    #[test]
    fn history_replay_drops_private_thinking_without_losing_public_text() {
        /* AG-UI reload decision table. Causes: C1 committed assistant content
         * contains Thinking plus Text; C2 it contains only Thinking. Effects:
         * E1 C1 replays one assistant message with public text; E2 C2 replays
         * no empty message; E3 neither rule leaks thinking bytes or invents a
         * live reasoning phase. Rules: R1 C1=>E1+E3; R2 C2=>E2+E3. */
        let messages = vec![
            Message::new(
                Id("a1".into()),
                Role::Assistant,
                vec![
                    ContentBlock::Thinking {
                        text: "private-history".into(),
                        signature: None,
                    },
                    ContentBlock::text("public history"),
                ],
            ),
            Message::new(
                Id("a2".into()),
                Role::Assistant,
                vec![ContentBlock::Thinking {
                    text: "private-only".into(),
                    signature: None,
                }],
            ),
        ];
        let encoded = encode_history(&messages);
        assert_eq!(
            encoded,
            vec![json!({
                "id": "a1",
                "role": "assistant",
                "content": "public history",
            })]
        );
        assert!(!serde_json::to_string(&encoded).unwrap().contains("private"));
    }

    // Post the projection change: an assistant message whose only block is an
    // empty-string Text is dropped by `fold_messages`, so the AG-UI stream
    // brackets the run with RUN_STARTED/RUN_FINISHED and emits no spurious
    // TEXT_MESSAGE_* frames.
    #[test]
    fn an_empty_text_only_assistant_turn_emits_no_text_message() {
        // Causes: the fixtures below establish `an empty text only assistant turn` with the
        // concrete inputs, state, dependencies, and failure triggers used by this case.
        // Effects: the observable result `emits no text message` and every asserted state
        // transition or side effect must hold.
        // Constraints/invariants: this adapter owns only its public wire mapping; the shared
        // neutral Runtime and committed facts remain the single execution authority.
        // Coverage rationale: `an empty text only assistant turn` is one independent branch
        // selecting `emits no text message`; a multi-row decision table is not applicable, and
        // sibling tests own alternate causes.
        let outcome = StepOutcome::ended(
            vec![Message::new(
                Id("a1".into()),
                Role::Assistant,
                vec![ContentBlock::text("")],
            )],
            EndCause::NaturalEnd,
        );
        let events = encode_step(&outcome, "t1", "r1");
        assert!(
            events.iter().all(|e| !matches!(
                e,
                AgUiEvent::TextMessageStart { .. }
                    | AgUiEvent::TextMessageContent { .. }
                    | AgUiEvent::TextMessageEnd { .. }
            )),
            "an all-empty-text assistant turn must emit no text message: {events:?}"
        );
        assert!(matches!(events.first(), Some(AgUiEvent::RunStarted { .. })));
        assert!(matches!(events.last(), Some(AgUiEvent::RunFinished { .. })));
    }

    // Stateful completion for a streamed turn that ran a server tool to completion:
    // the committed step carries the assistant tool-use *and* its tool-role result.
    // The live prefix already streamed START+ARGS, so the tail closes the call with
    // TOOL_CALL_END and emits the TOOL_CALL_RESULT (minted `<run>-tr-0`) before
    // RUN_FINISHED — the inline-seq path distinct from the streaming transcoder.
    #[test]
    fn close_emits_tool_end_then_result_for_a_server_executed_tool() {
        // Causes: the fixtures below establish `close` with the concrete inputs, state,
        // dependencies, and failure triggers used by this case.
        // Effects: the observable result `emits tool end then result for a server executed tool`
        // and every asserted state transition or side effect must hold.
        // Constraints/invariants: this adapter owns only its public wire mapping; the shared
        // neutral Runtime and committed facts remain the single execution authority.
        // Coverage rationale: `close` is one independent branch selecting `emits tool end then
        // result for a server executed tool`; a multi-row decision table is not applicable, and
        // sibling tests own alternate causes.
        let outcome = StepOutcome::ended(
            vec![
                Message {
                    id: Id("a1".into()),
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: "c1".into(),
                        name: "read".into(),
                        input: json!({"path": "x"}),
                    }],
                },
                Message {
                    id: Id("t1".into()),
                    role: Role::Tool,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "c1".into(),
                        content: vec![ContentBlock::text("42")],
                        is_error: false,
                    }],
                },
            ],
            awaken_agent_contract::agent::run::EndCause::NaturalEnd,
        );
        let mut encoder = AgUiEncoder::new("t1", "r1");
        encoder.fact(&Fact::RunStarted);
        encoder.delta(&Delta::ToolCallDelta {
            id: "c1".into(),
            name: "read".into(),
            args_delta: json!({"path": "x"}).to_string(),
        });
        let events = encoder.complete(&outcome);
        // START/ARGS were streamed live; the tail must not re-open them.
        assert!(events.iter().all(|e| !matches!(
            e,
            AgUiEvent::ToolCallStart { .. } | AgUiEvent::ToolCallArgs { .. }
        )));
        let end = events
            .iter()
            .position(
                |e| matches!(e, AgUiEvent::ToolCallEnd { tool_call_id } if tool_call_id == "c1"),
            )
            .expect("TOOL_CALL_END for the streamed call");
        let result = events
            .iter()
            .position(|e| {
                matches!(
                    e,
                    AgUiEvent::ToolCallResult { message_id, tool_call_id, content }
                        if message_id == "r1-tr-0" && tool_call_id == "c1" && content == "42"
                )
            })
            .expect("TOOL_CALL_RESULT keyed by the answered call, minted r1-tr-0");
        assert!(end < result, "END precedes RESULT: {events:?}");
        assert!(matches!(events.last(), Some(AgUiEvent::RunFinished { .. })));
    }

    #[test]
    fn completion_reconciles_text_only_prefix_with_committed_tools() {
        // Causes: the fixtures below establish `completion reconciles text only prefix with
        // committed tools` with the concrete inputs, state, dependencies, and failure triggers used
        // by this case.
        // Effects: the observable result `all output, state, side-effect, error, and terminal
        // assertions below hold together` and every asserted state transition or side effect must
        // hold.
        // Constraints/invariants: this adapter owns only its public wire mapping; the shared
        // neutral Runtime and committed facts remain the single execution authority.
        // Coverage rationale: `completion reconciles text only prefix with committed tools` is one
        // independent branch selecting `all output, state, side-effect, error, and terminal
        // assertions below hold together`; a multi-row decision table is not applicable, and
        // sibling tests own alternate causes.
        // CE-AG7: visible text, L=empty, F={c1}. Completion must close text and
        // emit the committed tool's full START/ARGS/END bracket exactly once.
        let outcome = StepOutcome::ended(
            vec![Message {
                id: Id("a1".into()),
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "c1".into(),
                    name: "read".into(),
                    input: json!({"path": "x"}),
                }],
            }],
            awaken_agent_contract::agent::run::EndCause::NaturalEnd,
        );
        let mut encoder = AgUiEncoder::new("t1", "r1");
        encoder.fact(&Fact::RunStarted);
        encoder.delta(&Delta::TextDelta { delta: "hi".into() });
        let events = encoder.complete(&outcome);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgUiEvent::ToolCallStart { .. }))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgUiEvent::ToolCallArgs { .. }))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgUiEvent::ToolCallEnd { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn completion_reconciles_partial_and_live_only_tool_sets() {
        // Causes: the fixtures below establish `completion reconciles partial and live only tool
        // sets` with the concrete inputs, state, dependencies, and failure triggers used by this
        // case.
        // Effects: the observable result `all output, state, side-effect, error, and terminal
        // assertions below hold together` and every asserted state transition or side effect must
        // hold.
        // Constraints/invariants: this adapter owns only its public wire mapping; the shared
        // neutral Runtime and committed facts remain the single execution authority.
        // Coverage rationale: `completion reconciles partial and live only tool sets` is one
        // independent branch selecting `all output, state, side-effect, error, and terminal
        // assertions below hold together`; a multi-row decision table is not applicable, and
        // sibling tests own alternate causes.
        // CE-AG8/AG9/AG10: L={c1,live-only}, F={c1,c2}. c1 receives only its
        // missing args suffix+END, c2 receives a full bracket, and live-only is
        // closed so no START remains unmatched.
        let outcome = StepOutcome::ended(
            vec![Message {
                id: Id("a1".into()),
                role: Role::Assistant,
                content: vec![
                    ContentBlock::tool_use("c1", "read", json!({"path":"x"})),
                    ContentBlock::tool_use("c2", "write", json!({"path":"y"})),
                ],
            }],
            awaken_agent_contract::agent::run::EndCause::NaturalEnd,
        );
        let mut encoder = AgUiEncoder::new("t1", "r1");
        encoder.fact(&Fact::RunStarted);
        encoder.delta(&Delta::ToolCallDelta {
            id: "c1".into(),
            name: "read".into(),
            args_delta: "{\"path\":".into(),
        });
        encoder.delta(&Delta::ToolCallDelta {
            id: "live-only".into(),
            name: "probe".into(),
            args_delta: String::new(),
        });
        let events = encoder.complete(&outcome);
        let ended = events
            .iter()
            .filter_map(|event| match event {
                AgUiEvent::ToolCallEnd { tool_call_id } => Some(tool_call_id.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(ended, vec!["c1", "c2", "live-only"]);
        assert!(events.iter().any(
            |event| matches!(event, AgUiEvent::ToolCallStart { tool_call_id, .. } if tool_call_id == "c2")
        ));
        assert!(events.iter().any(
            |event| matches!(event, AgUiEvent::ToolCallArgs { tool_call_id, delta } if tool_call_id == "c1" && delta == "\"x\"}")
        ));
    }

    #[test]
    fn reasoning_only_prefix_does_not_hide_committed_text_or_duplicate_run_start() {
        // Causes: the fixtures below establish `reasoning only prefix does not hide committed text
        // or duplicate run start` with the concrete inputs, state, dependencies, and failure
        // triggers used by this case.
        // Effects: the observable result `all output, state, side-effect, error, and terminal
        // assertions below hold together` and every asserted state transition or side effect must
        // hold.
        // Constraints/invariants: this adapter owns only its public wire mapping; the shared
        // neutral Runtime and committed facts remain the single execution authority.
        // Coverage rationale: `reasoning only prefix does not hide committed text or duplicate run
        // start` is one independent branch selecting `all output, state, side-effect, error, and
        // terminal assertions below hold together`; a multi-row decision table is not applicable,
        // and sibling tests own alternate causes.
        // Decision table rule CE-AG3/AG4: RUN_STARTED plus private reasoning is
        // a lifecycle prefix, not public assistant text. Completion closes the
        // same reasoning id before committed text, neither repeats RUN_STARTED
        // nor drops the answer, and then reaches exactly one terminal event.
        let outcome = StepOutcome::ended(
            vec![Message::text(Id("a1".into()), Role::Assistant, "answer")],
            awaken_agent_contract::agent::run::EndCause::NaturalEnd,
        );
        let mut encoder = AgUiEncoder::new("t1", "r1");
        assert_eq!(encoder.fact(&Fact::RunStarted).len(), 1);
        assert_eq!(
            encoder.delta(&Delta::ReasoningDelta {
                delta: "hmm".into()
            }),
            vec![AgUiEvent::ReasoningStart {
                message_id: "r1-reasoning-0".into(),
            }]
        );
        let events = encoder.complete(&outcome);
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, AgUiEvent::RunStarted { .. }))
        );
        assert!(events.iter().any(
            |event| matches!(event, AgUiEvent::TextMessageContent { delta, .. } if delta == "answer")
        ));
        assert_eq!(
            events.first(),
            Some(&AgUiEvent::ReasoningEnd {
                message_id: "r1-reasoning-0".into(),
            })
        );
        assert!(matches!(events.last(), Some(AgUiEvent::RunFinished { .. })));
    }

    #[test]
    fn failure_closes_reasoning_before_terminal_and_rejects_late_deltas() {
        /* Failure decision table. Causes: C1 reasoning is open; C2 the stream
         * fails; C3 content arrives after failure. Effects: E1 close the exact
         * reasoning id; E2 emit one classified RUN_ERROR after E1; E3 terminal
         * state is absorbing. Rule R1 C1+C2=>E1 then E2; R2 C2+C3=>E3. */
        let mut encoder = AgUiEncoder::new("t1", "r1");
        encoder.fact(&Fact::RunStarted);
        encoder.delta(&Delta::ReasoningDelta {
            delta: "private".into(),
        });
        assert_eq!(
            encoder.fail_with_code("inference_failed", "upstream failed"),
            vec![
                AgUiEvent::ReasoningEnd {
                    message_id: "r1-reasoning-0".into(),
                },
                AgUiEvent::RunError {
                    message: "upstream failed".into(),
                    code: Some("inference_failed".into()),
                },
            ]
        );
        assert!(
            encoder
                .delta(&Delta::ReasoningDelta {
                    delta: "late private".into(),
                })
                .is_empty()
        );
    }

    #[test]
    fn reasoning_only_success_closes_without_an_empty_text_message() {
        /* Reasoning-only success rule. Causes: C1 a reasoning phase is open;
         * C2 the committed successful outcome has no public assistant text.
         * Effects: E1 close the exact reasoning id; E2 emit RUN_FINISHED after
         * E1; E3 emit no TEXT_MESSAGE frame. This is one independent rule;
         * text and failure terminals are covered by the adjacent table rows. */
        let mut encoder = AgUiEncoder::new("t1", "r1");
        encoder.fact(&Fact::RunStarted);
        encoder.delta(&Delta::ReasoningDelta {
            delta: "private-only".into(),
        });
        let events = encoder.complete(&StepOutcome::ended(Vec::new(), EndCause::NaturalEnd));
        assert_eq!(
            events,
            vec![
                AgUiEvent::ReasoningEnd {
                    message_id: "r1-reasoning-0".into(),
                },
                AgUiEvent::RunFinished {
                    thread_id: "t1".into(),
                    run_id: "r1".into(),
                },
            ]
        );
    }

    #[test]
    fn mismatched_live_tool_prefix_fails_closed_and_balances_events() {
        // Causes: the fixtures below establish `mismatched live tool prefix fails closed and
        // balances events` with the concrete inputs, state, dependencies, and failure triggers used
        // by this case.
        // Effects: the observable result `all output, state, side-effect, error, and terminal
        // assertions below hold together` and every asserted state transition or side effect must
        // hold.
        // Constraints/invariants: this adapter owns only its public wire mapping; the shared
        // neutral Runtime and committed facts remain the single execution authority.
        // Coverage rationale: `mismatched live tool prefix fails closed and balances events` is one
        // independent branch selecting `all output, state, side-effect, error, and terminal
        // assertions below hold together`; a multi-row decision table is not applicable, and
        // sibling tests own alternate causes.
        // Extended CE-AG11: live args that are not a prefix of committed args
        // cannot be repaired. Close the tool and terminate with one RUN_ERROR.
        let outcome = StepOutcome::ended(
            vec![Message {
                id: Id("a1".into()),
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use(
                    "c1",
                    "read",
                    json!({"path":"committed"}),
                )],
            }],
            awaken_agent_contract::agent::run::EndCause::NaturalEnd,
        );
        let mut encoder = AgUiEncoder::new("t1", "r1");
        encoder.delta(&Delta::ToolCallDelta {
            id: "c1".into(),
            name: "read".into(),
            args_delta: "{\"path\":\"different\"}".into(),
        });
        let events = encoder.complete(&outcome);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgUiEvent::ToolCallEnd { .. }))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgUiEvent::RunError { .. }))
                .count(),
            1
        );
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, AgUiEvent::RunFinished { .. }))
        );
    }
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    /// @exhaustive StreamTerminalKind(3) = 3
    /// @obligation ui_stream.terminal_projection_is_exact_fail_closed_and_absorbing
    #[test]
    fn ag_ui_terminal_category_mapping_is_total_and_exact() {
        for tag in 0_u8..=2 {
            let kind = match tag {
                0 => StreamTerminalKind::Awaiting,
                1 => StreamTerminalKind::Finished,
                _ => StreamTerminalKind::Failed,
            };
            let projected = ag_ui_terminal_class(kind);
            match projected {
                AgUiTerminalClass::Finished => assert!(matches!(
                    kind,
                    StreamTerminalKind::Awaiting | StreamTerminalKind::Finished
                )),
                AgUiTerminalClass::Error => assert_eq!(kind, StreamTerminalKind::Failed),
            }
        }
    }
}
