use super::*;
use async_trait::async_trait;
use awaken_agent_contract::agent::message::Message as AgentMessage;
use http_body_util::BodyExt as _;

struct DummyRuns;

#[async_trait]
impl Runs for DummyRuns {
    async fn run(
        &self,
        _operation_id: &str,
        _thread: &str,
        _agent: Option<String>,
        _messages: Vec<AgentMessage>,
    ) -> Result<StepOutcome, RunError> {
        unreachable!()
    }
    async fn resume(
        &self,
        _operation_id: &str,
        _thread: &str,
        _tool_use_id: &str,
        _resume: RunResume,
    ) -> Result<StepOutcome, RunError> {
        unreachable!()
    }
    async fn pending(
        &self,
        _thread: &str,
    ) -> Result<Option<awaken_runtime_contract::runs::Pending>, RunError> {
        Ok(None)
    }
    async fn history(&self, _thread: &str) -> Result<Vec<AgentMessage>, RunError> {
        Ok(Vec::new())
    }
    fn model(&self) -> String {
        "dummy".into()
    }
}

#[tokio::test]
async fn subscribe_lagged_subscriber_recovers_canonical_task_snapshot_instead_of_truncating() {
    let state = A2aState::new(Arc::new(DummyRuns), None, awaken_time::system_clock()).unwrap();
    let working = Task {
        kind: crate::types::TaskKind::Task,
        id: "task-lag".into(),
        context_id: "ctx-lag".into(),
        status: crate::types::TaskStatus {
            state: TaskState::Working,
            message: None,
            timestamp: None,
        },
        artifacts: Vec::new(),
        history: Vec::new(),
        metadata: None,
    };
    state.record_task(working, None).await.unwrap();

    let response = subscribe_response(
        state.clone(),
        "task-lag".into(),
        None,
        None,
        ProtocolVersion::V1,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // Overflow the 128-slot broadcast channel BEFORE the slow subscriber reads
    // so the subscriber hits `RecvError::Lagged(_)`.
    for idx in 0..160 {
        let update = StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
            kind: crate::types::TaskArtifactUpdateKind::ArtifactUpdate,
            task_id: "task-lag".into(),
            context_id: "ctx-lag".into(),
            artifact: Artifact {
                artifact_id: "response".into(),
                name: Some("response".into()),
                description: None,
                extensions: Vec::new(),
                metadata: None,
                parts: vec![Part::text(format!("chunk-{idx}"))],
            },
            append: Some(true),
            last_chunk: Some(false),
            metadata: None,
        });
        state.publish("task-lag", None, update).await.unwrap();
    }
    // Record the canonical Completed task so lag recovery delivers the terminal snapshot.
    let completed = Task {
        kind: crate::types::TaskKind::Task,
        id: "task-lag".into(),
        context_id: "ctx-lag".into(),
        status: crate::types::TaskStatus {
            state: TaskState::Completed,
            message: Some(crate::types::Message::agent_text(
                "final-msg",
                "canonical-done",
            )),
            timestamp: None,
        },
        artifacts: Vec::new(),
        history: Vec::new(),
        metadata: None,
    };
    state.record_task(completed, None).await.unwrap();

    let body = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        response.into_body().collect(),
    )
    .await
    .expect("lagged SSE stream must converge and close after terminal canonical snapshot")
    .unwrap()
    .to_bytes();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(
        text.contains("canonical-done") && text.contains("TASK_STATE_COMPLETED"),
        "lagged subscriber must receive canonical terminal task snapshot, got: {text}"
    );
}
