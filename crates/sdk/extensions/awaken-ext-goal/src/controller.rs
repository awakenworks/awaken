// @formal entrypoint outcome.stable_run_identity_and_exactly_once_ack
//! Outcome application service coordinating ordinary Worker and Grader Runs.
//!
//! The controller owns iteration, recovery, prompts, and state transitions. It
//! depends only on the existing Runtime Run/Thread ports; applications retain
//! backend selection, durable ingress, live context construction, locking, and
//! protocol projection.

#[cfg(test)]
use awaken_agent_contract::agent::run::Record as RunRecord;
use awaken_agent_contract::{
    agent::{
        message::{Id as MessageId, Message, Role},
        run::{Id as RunId, RunState},
        thread::Id as ThreadId,
    },
    thread::{
        commit::coordinator::OperationCoordinator as CommitOperationCoordinator,
        read::{
            committed_thread_view::CommittedThreadView,
            recovery::RunRecoverySource,
            transcript::{TranscriptRange, TranscriptSliceSpec, TranscriptView},
        },
    },
};
use awaken_runtime_contract::{RunActivation, RuntimeRunContext};

use crate::outcome::{
    Definition, Evaluation, EvaluationResult, ExecutionFailure, Grade, GradeDecision, Grader,
    GraderError, GradingInput, Id, Phase, State, WorkerRunKind, grader_run_fault_message,
};
use crate::run_settlement::{OutcomeRuns, RunVerdict, Undecided, classify_run};
use crate::state::{
    Aggregate, Binding, Error as StateError, ThreadOutcomeState, acknowledgment_run_id,
    grader_run_id, worker_run_id,
};

#[derive(Debug, Clone, PartialEq)]
pub struct IterationReport {
    pub messages: Vec<Message>,
    pub outcome_id: Id,
    pub description: String,
    pub iteration: u32,
    pub result: EvaluationResult,
    pub explanation: String,
    /// What grading this round cost, as observed on the Judge Run's own Thread.
    /// `None` where no usage was recorded for it — including the synthesized
    /// round below, which closes an interrupted Outcome without ever grading.
    pub usage: Option<awaken_agent_contract::audit::model_request::TokenUsage>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub iterations: Vec<IterationReport>,
}

/// One exact terminal projection rebuilt from the Outcome's committed Thread
/// prefix. Infrastructure failure stays distinct from a rubric `Failed` report;
/// `source_run_id` correlates the ordinary Run lifecycle without storing a
/// second failure fact.
#[derive(Debug, Clone, PartialEq)]
pub enum CommittedOutcome {
    Completed(Report),
    Errored {
        failure: ExecutionFailure,
        source_run_id: Option<RunId>,
    },
}

#[derive(Debug, Clone)]
pub enum Error {
    ActiveDefinitionConflict {
        outcome_id: Id,
    },
    Busy {
        outcome_id: Id,
    },
    WorkerRunning {
        run_id: RunId,
    },
    WorkerAwaiting {
        run_id: RunId,
    },
    Domain(String),
    Persistence(String),
    Execution(ExecutionFailure),
    /// An undecided admission retains its typed original cause until the
    /// application edge. It does not become a persisted Outcome failure.
    Admission(std::sync::Arc<awaken_runtime_contract::execution::Error>),
    Serialization(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ActiveDefinitionConflict { outcome_id } => write!(
                formatter,
                "Outcome {} was replayed with a different definition",
                outcome_id.0
            ),
            Self::Busy { outcome_id } => write!(
                formatter,
                "Worker Thread already has active Outcome {}",
                outcome_id.0
            ),
            Self::WorkerRunning { run_id } => {
                write!(formatter, "Outcome Worker {} is already running", run_id.0)
            }
            Self::WorkerAwaiting { run_id } => write!(
                formatter,
                "Outcome Worker {} awaits external input; resume it before driving the Outcome",
                run_id.0
            ),
            Self::Domain(message) => write!(formatter, "Outcome transition failed: {message}"),
            Self::Persistence(message) => {
                write!(formatter, "Outcome persistence failed: {message}")
            }
            Self::Execution(failure) => write!(formatter, "Outcome execution failed: {failure:?}"),
            Self::Admission(error) => write!(formatter, "Outcome Run admission failed: {error}"),
            Self::Serialization(message) => {
                write!(formatter, "Outcome serialization failed: {message}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Admission(source) => Some(source.as_ref()),
            _ => None,
        }
    }
}

struct WorkerExecution {
    state: RunState,
    message_start: usize,
}

/// What a controller may do with Runs, fixed by its constructor.
///
/// Decision table (`run_capability_decides_whether_a_controller_may_touch_runs`):
/// | Rule | constructor | Effect of executing or settling a Run |
/// |---|---|---|
/// | X1 | `Controller::new` | the bound Run port answers |
/// | X2 | `Controller::preparation` | refused: `Domain("Outcome preparation cannot execute a Run")` |
#[derive(Clone, Copy)]
enum RunCapability<'a> {
    Executing(&'a dyn OutcomeRuns),
    Preparation,
}

impl<'a> RunCapability<'a> {
    fn runs(self) -> Result<&'a dyn OutcomeRuns, Error> {
        match self {
            Self::Executing(runs) => Ok(runs),
            Self::Preparation => Err(Error::Domain(
                "Outcome preparation cannot execute a Run".into(),
            )),
        }
    }
}

/// One Outcome controller bound to its Worker Thread and ordinary Run ports.
/// The object holds no mutable truth; every call rebuilds from committed Thread
/// state, so a replacement process may construct another controller and resume.
pub struct Controller<'a> {
    thread_id: &'a ThreadId,
    reader: &'a dyn CommittedThreadView,
    state: ThreadOutcomeState<'a>,
    runs: RunCapability<'a>,
    run_context: RuntimeRunContext,
    grader: &'a dyn Grader,
}

impl<'a> Controller<'a> {
    #[must_use]
    pub fn new(
        thread_id: &'a ThreadId,
        reader: &'a dyn CommittedThreadView,
        recovery: &'a dyn RunRecoverySource,
        coordinator: &'a dyn CommitOperationCoordinator,
        executor: &'a dyn OutcomeRuns,
        run_context: RuntimeRunContext,
        grader: &'a dyn Grader,
    ) -> Self {
        Self {
            thread_id,
            reader,
            state: ThreadOutcomeState::new(thread_id, recovery, coordinator),
            runs: RunCapability::Executing(executor),
            run_context,
            grader,
        }
    }

    /// Preparation has no execution capability. Its durable create/CAS path
    /// uses the same controller and codec without manufacturing a Run adapter.
    #[must_use]
    pub fn preparation(
        thread_id: &'a ThreadId,
        reader: &'a dyn CommittedThreadView,
        recovery: &'a dyn RunRecoverySource,
        coordinator: &'a dyn CommitOperationCoordinator,
        grader: &'a dyn Grader,
    ) -> Self {
        Self {
            thread_id,
            reader,
            state: ThreadOutcomeState::new(thread_id, recovery, coordinator),
            runs: RunCapability::Preparation,
            run_context: RuntimeRunContext::new(),
            grader,
        }
    }

    /// Define a new Outcome or recover the active matching definition, then
    /// drive it until a terminal result or an external-input boundary.
    pub async fn define_or_resume(
        &self,
        outcome_id: Id,
        definition: Definition,
        binding: Binding,
    ) -> Result<Report, Error> {
        let _ = self.prepare(outcome_id, definition, binding).await?;
        self.resume_active()
            .await?
            .ok_or_else(|| Error::Persistence("prepared Outcome is not active".into()))
    }

    /// Validate and durably create one Outcome, or accept an exact replay of the
    /// stable command. This phase performs no Worker or Grader Run; the command
    /// owner already retains the Outcome identity and needs no process-local
    /// receipt before [`Self::resume_active`].
    pub async fn prepare(
        &self,
        outcome_id: Id,
        definition: Definition,
        binding: Binding,
    ) -> Result<u64, Error> {
        definition
            .validate()
            .map_err(|error| Error::Domain(error.to_string()))?;
        for _ in 0..4 {
            match self.state.active().await.map_err(state_error)? {
                Some(active) => {
                    if active.state.outcome_id != outcome_id {
                        return Err(Error::Busy {
                            outcome_id: active.state.outcome_id,
                        });
                    }
                    if active.definition != definition {
                        return Err(Error::ActiveDefinitionConflict {
                            outcome_id: active.state.outcome_id,
                        });
                    }
                    return self
                        .state
                        .preparation_commit_cursor(&outcome_id)
                        .await
                        .map_err(state_error);
                }
                None => {
                    // A crash may occur after the exact Outcome reached a terminal
                    // Thread state but before the Session command was acknowledged.
                    // Reuse that aggregate by stable id; never create a second
                    // Outcome or infer completion from an adapter receipt.
                    match self.state.load(&outcome_id).await {
                        Ok(existing) if existing.definition == definition => {
                            if !existing.state.phase.is_terminal() {
                                return Err(Error::Persistence(
                                    "Outcome lost its active pointer before reaching a terminal phase"
                                        .into(),
                                ));
                            }
                            return self
                                .state
                                .preparation_commit_cursor(&outcome_id)
                                .await
                                .map_err(state_error);
                        }
                        Ok(_) => {
                            return Err(Error::ActiveDefinitionConflict { outcome_id });
                        }
                        Err(StateError::NotFound(_)) => {}
                        Err(error) => return Err(state_error(error)),
                    }
                    let state = State::new(
                        outcome_id.clone(),
                        self.reader.committed_messages(self.thread_id).len(),
                    );
                    match self.state.create(&definition, &binding, &state).await {
                        Ok(()) => {
                            return self
                                .state
                                .preparation_commit_cursor(&outcome_id)
                                .await
                                .map_err(state_error);
                        }
                        Err(StateError::AlreadyActive(_) | StateError::ConcurrentCommit { .. }) => {
                            continue;
                        }
                        Err(error) => return Err(state_error(error)),
                    }
                }
            }
        }
        Err(Error::Persistence(
            "Outcome preparation did not converge after concurrent Thread commits".into(),
        ))
    }

    /// Continue the one active Outcome from committed Thread state. `None`
    /// means the Thread has no active Outcome; callers must not reconstruct a
    /// definition or keep a parallel continuation registry.
    pub async fn resume_active(&self) -> Result<Option<Report>, Error> {
        let Some(aggregate) = self.state.active().await.map_err(state_error)? else {
            return Ok(None);
        };
        self.drive(aggregate).await.map(Some)
    }

    /// Read one exact terminal Outcome from committed Thread truth. Absent and
    /// active aggregates return `None`; completed and infrastructure-errored
    /// aggregates remain a closed typed projection. This query never drives a
    /// Run or mutates Thread state.
    pub async fn committed_projection(
        &self,
        outcome_id: &Id,
    ) -> Result<Option<CommittedOutcome>, Error> {
        Self::committed_projection_from_state(&self.state, outcome_id).await
    }

    /// Read the same terminal projection without constructing execution ports.
    /// Hosts use their ordinary commit/read adapter even before Session runtime
    /// realization; all classification remains in this one application query.
    pub async fn committed_projection_from_state(
        state: &ThreadOutcomeState<'_>,
        outcome_id: &Id,
    ) -> Result<Option<CommittedOutcome>, Error> {
        let projection = match state.projection(outcome_id).await {
            Ok(projection) => projection,
            Err(StateError::NotFound(_)) => return Ok(None),
            Err(error) => return Err(state_error(error)),
        };
        match &projection.aggregate.state.phase {
            Phase::Completed { .. } => report_from(&projection.aggregate, &projection.messages)
                .map(CommittedOutcome::Completed)
                .map(Some),
            Phase::Errored { failure } => Ok(Some(CommittedOutcome::Errored {
                source_run_id: failure_source_run_id(&projection.aggregate, failure),
                failure: failure.clone(),
            })),
            _ => Ok(None),
        }
    }

    async fn drive(&self, mut aggregate: Aggregate) -> Result<Report, Error> {
        loop {
            match aggregate.state.phase.clone() {
                Phase::Defined => {
                    let expected = aggregate.state.version;
                    aggregate
                        .state
                        .start(worker_run_id(&aggregate.state.outcome_id, 0))
                        .map_err(domain_error)?;
                    self.commit(expected, &aggregate.state, None).await?;
                }
                Phase::RunningWorker {
                    iteration,
                    run_id,
                    kind,
                } => {
                    let expected = aggregate.state.version;
                    let worker = match self
                        .drive_worker(&aggregate, iteration, kind, run_id.clone())
                        .await
                    {
                        Ok(worker) => worker,
                        Err(error) if closed_admission(&error) => {
                            aggregate
                                .state
                                .fail(ExecutionFailure::WorkerFailed(error.to_string()))
                                .map_err(domain_error)?;
                            self.commit(expected, &aggregate.state, None).await?;
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    match self.verdict(&run_id, &worker.state).await? {
                        RunVerdict::Completed => {
                            let cursor = self.reader.committed_messages(self.thread_id).len();
                            aggregate
                                .state
                                .worker_completed(
                                    &run_id,
                                    grader_run_id(&aggregate.state.outcome_id, iteration),
                                    worker.message_start,
                                    cursor,
                                )
                                .map_err(domain_error)?;
                            self.commit(expected, &aggregate.state, None).await?;
                        }
                        RunVerdict::Interrupted => {
                            aggregate.state.interrupt();
                            self.commit(expected, &aggregate.state, None).await?;
                        }
                        RunVerdict::Awaiting => return Err(Error::WorkerAwaiting { run_id }),
                        RunVerdict::Failed => {
                            aggregate
                                .state
                                .fail(ExecutionFailure::WorkerFailed(format!(
                                    "Worker Run ended in {:?}",
                                    worker.state
                                )))
                                .map_err(domain_error)?;
                            self.commit(expected, &aggregate.state, None).await?;
                        }
                    }
                }
                Phase::Evaluating {
                    iteration,
                    grader_run_id,
                    message_start,
                } => {
                    let expected = aggregate.state.version;
                    let input = self.grading_input(&aggregate, iteration, message_start)?;
                    let grade = match self.grader.grade(&aggregate.binding.grader, &input).await {
                        Ok(grade) => grade,
                        Err(error) => {
                            if self.grading_was_interrupted(&grader_run_id, &error).await? {
                                aggregate.state.interrupt();
                                self.commit(expected, &aggregate.state, None).await?;
                                continue;
                            }
                            let failure = match error {
                                GraderError::InvalidOutput(message) => {
                                    ExecutionFailure::InvalidGraderOutput(message)
                                }
                                GraderError::Execution(message) => {
                                    ExecutionFailure::GraderUnavailable(message)
                                }
                                GraderError::RunFault { state, .. } => {
                                    ExecutionFailure::GraderUnavailable(grader_run_fault_message(
                                        &state,
                                    ))
                                }
                                GraderError::Interrupted => unreachable!(),
                            };
                            aggregate.state.fail(failure).map_err(domain_error)?;
                            self.commit(expected, &aggregate.state, None).await?;
                            continue;
                        }
                    };
                    let evaluation = Evaluation {
                        iteration,
                        worker_run_id: worker_run_id(&aggregate.state.outcome_id, iteration),
                        grader_run_id: grader_run_id.clone(),
                        message_start,
                        message_end: aggregate.state.transcript_cursor,
                        grade: grade.clone(),
                    };
                    aggregate
                        .state
                        .apply_grade(
                            &aggregate.definition,
                            &grader_run_id,
                            &grade,
                            next_run_id(&aggregate, iteration, &grade),
                        )
                        .map_err(domain_error)?;
                    self.commit(expected, &aggregate.state, Some(&evaluation))
                        .await?;
                    aggregate.evaluations.push(evaluation);
                }
                Phase::Acknowledging { run_id } => {
                    let expected = aggregate.state.version;
                    let acknowledgment =
                        match self.drive_acknowledgment(&aggregate, run_id.clone()).await {
                            Ok(state) => state,
                            Err(error) if closed_admission(&error) => {
                                aggregate
                                    .state
                                    .fail(ExecutionFailure::WorkerFailed(error.to_string()))
                                    .map_err(domain_error)?;
                                self.commit(expected, &aggregate.state, None).await?;
                                continue;
                            }
                            Err(error) => return Err(error),
                        };
                    match self.verdict(&run_id, &acknowledgment).await? {
                        RunVerdict::Completed => aggregate
                            .state
                            .acknowledgment_completed(&run_id)
                            .map_err(domain_error)?,
                        RunVerdict::Interrupted => {
                            aggregate.state.interrupt();
                        }
                        RunVerdict::Awaiting | RunVerdict::Failed => aggregate
                            .state
                            .fail(ExecutionFailure::WorkerFailed(format!(
                                "acknowledgment Run ended in {acknowledgment:?}"
                            )))
                            .map_err(domain_error)?,
                    }
                    self.commit(expected, &aggregate.state, None).await?;
                }
                Phase::Completed { .. } => return self.report(&aggregate),
                Phase::Errored { failure } => return Err(Error::Execution(failure)),
            }
        }
    }

    async fn drive_worker(
        &self,
        aggregate: &Aggregate,
        iteration: u32,
        kind: WorkerRunKind,
        run_id: RunId,
    ) -> Result<WorkerExecution, Error> {
        if self.reader.run_state(&run_id) == Some(RunState::Running) {
            return Err(Error::WorkerRunning { run_id });
        }
        if let Some(state) = self.reader.run_state(&run_id) {
            let transcript = self.reader.committed_messages(self.thread_id);
            let input_id = worker_input_id(&aggregate.state.outcome_id, iteration);
            let message_start = transcript
                .iter()
                .enumerate()
                .skip(aggregate.state.transcript_cursor)
                .find(|(_, message)| message.id.0 == input_id)
                .map(|(index, _)| index + 1)
                .ok_or_else(|| {
                    Error::Serialization(
                        "recovered Worker Run is missing its deterministic input".into(),
                    )
                })?;
            return Ok(WorkerExecution {
                state,
                message_start,
            });
        }
        let before = self.reader.committed_messages(self.thread_id).len();
        let input = Message::text(
            MessageId(worker_input_id(&aggregate.state.outcome_id, iteration)),
            Role::User,
            worker_prompt(aggregate, kind),
        );
        let activation = RunActivation::new(
            run_id,
            self.thread_id.clone(),
            aggregate.binding.worker.clone(),
            vec![input],
        );
        let state = self
            .runs
            .runs()?
            .execute(activation, self.run_context.clone())
            .await
            .map_err(worker_execution_error)?;
        Ok(WorkerExecution {
            state,
            message_start: before.saturating_add(1),
        })
    }

    async fn grading_was_interrupted(
        &self,
        expected_run: &RunId,
        error: &GraderError,
    ) -> Result<bool, Error> {
        match error {
            GraderError::Interrupted => Ok(true),
            GraderError::RunFault { run_id, state } => {
                if run_id != expected_run
                    || !matches!(classify_run(state, None), Err(Undecided::NeedsSettlement))
                {
                    return Err(Error::Domain(
                        "Grader fault must name the exact expected Judge Run and a committed fault"
                            .into(),
                    ));
                }
                Ok(matches!(
                    self.verdict(run_id, state).await?,
                    RunVerdict::Interrupted
                ))
            }
            GraderError::Execution(_) | GraderError::InvalidOutput(_) => Ok(false),
        }
    }

    /// Classify one terminal Outcome Run (see
    /// [`classify_run`]); only a fault reads the durable settlement, and a
    /// settlement that is not durable yet leaves the Run to a later drive.
    async fn verdict(&self, run_id: &RunId, state: &RunState) -> Result<RunVerdict, Error> {
        let settlement = match classify_run(state, None) {
            Err(Undecided::NeedsSettlement) => self
                .runs
                .runs()?
                .settlement(run_id)
                .await
                .map_err(|error| Error::Persistence(error.to_string()))?,
            decided => return decided.map_err(|_| unsettled(run_id)),
        };
        classify_run(state, Some(settlement)).map_err(|_| unsettled(run_id))
    }

    async fn drive_acknowledgment(
        &self,
        aggregate: &Aggregate,
        run_id: RunId,
    ) -> Result<RunState, Error> {
        if self.reader.run_state(&run_id) == Some(RunState::Running) {
            return Err(Error::WorkerRunning { run_id });
        }
        if let Some(state) = self.reader.run_state(&run_id) {
            return Ok(state);
        }
        let activation = RunActivation::new(
            run_id,
            self.thread_id.clone(),
            aggregate.binding.worker.clone(),
            vec![Message::text(
                MessageId(format!(
                    "outcome/{}/ack/input",
                    aggregate.state.outcome_id.0
                )),
                Role::User,
                acknowledgment_prompt(),
            )],
        );
        self.runs
            .runs()?
            .execute(activation, self.run_context.clone())
            .await
            .map_err(worker_execution_error)
    }

    fn grading_input(
        &self,
        aggregate: &Aggregate,
        iteration: u32,
        message_start: usize,
    ) -> Result<GradingInput, Error> {
        let snapshot = self
            .reader
            .transcript_snapshot(self.thread_id, TranscriptView::RawCommitted);
        let start = u64::try_from(message_start).map_err(|_| {
            Error::Serialization("message start does not fit transcript index".into())
        })?;
        let end = u64::try_from(aggregate.state.transcript_cursor).map_err(|_| {
            Error::Serialization("message end does not fit transcript index".into())
        })?;
        let ranges = vec![TranscriptRange::new(start, end)];
        let slice = snapshot
            .slice(&TranscriptSliceSpec {
                snapshot: snapshot.reference().clone(),
                ranges: ranges.clone(),
            })
            .map_err(|error| Error::Serialization(error.to_string()))?;
        Ok(GradingInput {
            outcome_id: aggregate.state.outcome_id.clone(),
            iteration,
            description: aggregate.definition.description.clone(),
            rubric: aggregate.definition.rubric.clone(),
            transcript_snapshot: snapshot.reference().clone(),
            transcript_ranges: ranges,
            transcript: slice.messages.to_vec(),
            message_start,
            message_end: aggregate.state.transcript_cursor,
            worker_state: serde_json::to_value(&aggregate.state)
                .map_err(|error| Error::Serialization(error.to_string()))?,
            evidence: Vec::new(),
        })
    }

    async fn commit(
        &self,
        expected: u64,
        state: &State,
        evaluation: Option<&Evaluation>,
    ) -> Result<(), Error> {
        self.state
            .commit_if_current(expected, state, evaluation)
            .await
            .map_err(state_error)
    }

    fn report(&self, aggregate: &Aggregate) -> Result<Report, Error> {
        let transcript = self.reader.committed_messages(self.thread_id);
        report_from(aggregate, &transcript)
    }
}

fn worker_execution_error(error: awaken_runtime_contract::execution::Error) -> Error {
    if awaken_runtime_contract::diagnostic::run_admission_disposition(&error).is_some() {
        Error::Admission(std::sync::Arc::new(error))
    } else {
        // Provider/execution errors retain the historical active-head and
        // lost-response recovery behavior; only typed admission is new here.
        Error::Execution(ExecutionFailure::WorkerFailed(error.to_string()))
    }
}

fn unsettled(run_id: &RunId) -> Error {
    Error::WorkerRunning {
        run_id: run_id.clone(),
    }
}

fn closed_admission(error: &Error) -> bool {
    matches!(error, Error::Admission(source) if awaken_runtime_contract::diagnostic::run_admission_disposition(source) == Some(awaken_runtime_contract::diagnostic::RunAdmissionDisposition::Closed))
}

fn report_from(aggregate: &Aggregate, transcript: &[Message]) -> Result<Report, Error> {
    let mut iterations = aggregate
        .evaluations
        .iter()
        .map(|evaluation| {
            let start = evaluation.message_start.min(transcript.len());
            let end = evaluation.message_end.min(transcript.len());
            if start > end {
                return Err(Error::Serialization(format!(
                    "Outcome evaluation {} has an inverted transcript range",
                    evaluation.iteration
                )));
            }
            Ok(IterationReport {
                messages: transcript[start..end].to_vec(),
                outcome_id: aggregate.state.outcome_id.clone(),
                description: aggregate.definition.description.clone(),
                iteration: evaluation.iteration,
                result: evaluation_result(evaluation, &aggregate.definition),
                explanation: evaluation.grade.explanation.clone(),
                usage: evaluation.grade.usage,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if matches!(
        aggregate.state.phase,
        Phase::Completed {
            result: EvaluationResult::MaxIterationsReached
        }
    ) && let Some(last) = iterations.last_mut()
    {
        last.messages.extend_from_slice(
            &transcript[aggregate.state.transcript_cursor.min(transcript.len())..],
        );
    }
    if matches!(
        aggregate.state.phase,
        Phase::Completed {
            result: EvaluationResult::Interrupted
        }
    ) {
        // Managed permits exactly one terminal result for an evaluation cycle.
        // Acknowledgment is not another cycle: its State keeps the last Grade's
        // iteration, so cancellation replaces that cycle's provisional budget
        // result. Worker/Judge cancellation has no Grade at State::iteration and
        // therefore materializes the missing current cycle instead.
        if let Some(last) = iterations.last_mut().filter(|last| {
            last.iteration == aggregate.state.iteration
                && last.result == EvaluationResult::MaxIterationsReached
        }) {
            last.result = EvaluationResult::Interrupted;
            last.explanation = "the outcome was interrupted".into();
        } else {
            iterations.push(IterationReport {
                messages: Vec::new(),
                outcome_id: aggregate.state.outcome_id.clone(),
                description: aggregate.definition.description.clone(),
                iteration: aggregate.state.iteration,
                result: EvaluationResult::Interrupted,
                explanation: "the outcome was interrupted".into(),
                // No Judge Run graded this round, so there is no cost to claim.
                usage: None,
            });
        }
    }
    Ok(Report { iterations })
}

fn worker_prompt(aggregate: &Aggregate, kind: WorkerRunKind) -> String {
    match kind {
        WorkerRunKind::Initial => format!(
            "Work toward this Outcome and produce the deliverable.\nDescription: {}\nRubric: {}",
            aggregate.definition.description, aggregate.definition.rubric.0
        ),
        WorkerRunKind::Revision => format!(
            "Revise the deliverable for this Outcome. Grader feedback: {}",
            aggregate
                .evaluations
                .last()
                .map(|evaluation| evaluation.grade.explanation.as_str())
                .unwrap_or("the rubric is not yet satisfied")
        ),
    }
}

fn acknowledgment_prompt() -> &'static str {
    "The Outcome iteration limit was reached. Briefly acknowledge the remaining Grader feedback without starting another graded revision."
}

fn next_run_id(aggregate: &Aggregate, iteration: u32, grade: &Grade) -> RunId {
    if grade.decision == GradeDecision::NeedsRevision
        && iteration.saturating_add(1) >= aggregate.definition.max_iterations
    {
        acknowledgment_run_id(&aggregate.state.outcome_id)
    } else {
        worker_run_id(&aggregate.state.outcome_id, iteration.saturating_add(1))
    }
}

fn evaluation_result(evaluation: &Evaluation, definition: &Definition) -> EvaluationResult {
    match evaluation.grade.decision {
        GradeDecision::Satisfied => EvaluationResult::Satisfied,
        GradeDecision::NeedsRevision
            if evaluation.iteration.saturating_add(1) >= definition.max_iterations =>
        {
            EvaluationResult::MaxIterationsReached
        }
        GradeDecision::NeedsRevision => EvaluationResult::NeedsRevision,
        GradeDecision::Failed => EvaluationResult::Failed,
    }
}

/// Correlate an Outcome failure with the ordinary Run that produced it. This is
/// derived from the extension-owned stable identities and committed aggregate;
/// adapters must not parse RunId strings or persist a parallel failure owner.
fn failure_source_run_id(aggregate: &Aggregate, failure: &ExecutionFailure) -> Option<RunId> {
    match failure {
        ExecutionFailure::GraderUnavailable(_) | ExecutionFailure::InvalidGraderOutput(_) => Some(
            grader_run_id(&aggregate.state.outcome_id, aggregate.state.iteration),
        ),
        ExecutionFailure::WorkerFailed(_) => {
            let acknowledgment_failed = aggregate.evaluations.last().is_some_and(|evaluation| {
                evaluation.iteration == aggregate.state.iteration
                    && evaluation.grade.decision == GradeDecision::NeedsRevision
                    && evaluation.iteration.saturating_add(1) >= aggregate.definition.max_iterations
            });
            Some(if acknowledgment_failed {
                acknowledgment_run_id(&aggregate.state.outcome_id)
            } else {
                worker_run_id(&aggregate.state.outcome_id, aggregate.state.iteration)
            })
        }
        ExecutionFailure::Persistence(_) => None,
    }
}

fn worker_input_id(id: &Id, iteration: u32) -> String {
    format!("outcome/{}/worker/{iteration}/input", id.0)
}

fn domain_error(error: crate::outcome::Error) -> Error {
    Error::Domain(error.to_string())
}

fn state_error(error: StateError) -> Error {
    Error::Persistence(error.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use awaken_agent_contract::agent::run::EndCause;
    use awaken_agent_contract::{
        agent::{awaiting::ResumeTicket, state::Command as StateCommand},
        thread::{
            commit::{
                coordinator::{
                    Coordinator as CommitCoordinator, Error as CommitError,
                    OperationCoordinator as CommitOperationCoordinator,
                },
                operation::{CommitOperation, CommitReceipt},
                staged::{CommitRecord, ThreadCommit},
            },
            read::recovery::{RecoveryError, RunRecoverySnapshot, RunRecoverySource},
        },
    };
    use awaken_runtime_contract::ExecutableAgentSnapshot;
    use awaken_runtime_contract::execution::RunExecutor;
    use awaken_store_inmem::MemoryCommitCoordinator;

    use super::*;
    use crate::outcome::Rubric;
    use crate::run_settlement::RunSettlement;

    struct World {
        store: MemoryCommitCoordinator,
        commits: Mutex<Vec<ThreadCommit>>,
        replies: Mutex<VecDeque<String>>,
        states: Mutex<VecDeque<RunState>>,
        lost_response_after_commit: Mutex<Option<RunId>>,
        executions: AtomicUsize,
        settlement: Mutex<RunSettlement>,
        settlement_reads: Mutex<Vec<RunId>>,
    }

    impl World {
        fn new(replies: &[&str]) -> Self {
            Self {
                store: MemoryCommitCoordinator::new(awaken_time::system_clock()),
                commits: Mutex::new(Vec::new()),
                replies: Mutex::new(replies.iter().map(|reply| (*reply).into()).collect()),
                states: Mutex::new(VecDeque::new()),
                lost_response_after_commit: Mutex::new(None),
                executions: AtomicUsize::new(0),
                settlement: Mutex::new(RunSettlement::Settled {
                    cancellation_requested: false,
                }),
                settlement_reads: Mutex::new(Vec::new()),
            }
        }

        fn with_settlement(self, settlement: RunSettlement) -> Self {
            *self.settlement.lock().unwrap() = settlement;
            self
        }

        fn with_states(self, states: Vec<RunState>) -> Self {
            *self.states.lock().unwrap() = states.into();
            self
        }

        fn with_lost_response_after_commit(self, run_id: RunId) -> Self {
            *self.lost_response_after_commit.lock().unwrap() = Some(run_id);
            self
        }
    }

    #[async_trait]
    impl awaken_agent_contract::thread::commit::coordinator::Coordinator for World {
        async fn commit(&self, commit: ThreadCommit) -> Result<CommitRecord, CommitError> {
            let receipt = self.store.commit(commit.clone()).await?;
            self.commits.lock().unwrap().push(commit);
            Ok(receipt)
        }
    }

    #[async_trait]
    impl CommitOperationCoordinator for World {
        async fn commit_operation(
            &self,
            operation: CommitOperation,
        ) -> Result<CommitReceipt, CommitError> {
            let commit = operation.commit.clone();
            let receipt = self.store.commit_operation(operation).await?;
            if !receipt.duplicate {
                self.commits.lock().unwrap().push(commit);
            }
            Ok(receipt)
        }
    }

    #[async_trait]
    impl RunRecoverySource for World {
        async fn recovery_snapshot(
            &self,
            thread_id: &ThreadId,
            claimed_run_id: &RunId,
        ) -> Result<RunRecoverySnapshot, RecoveryError> {
            self.store
                .recovery_snapshot(thread_id, claimed_run_id)
                .await
        }
    }

    impl CommittedThreadView for World {
        fn committed_messages(&self, thread_id: &ThreadId) -> Vec<Message> {
            self.commits
                .lock()
                .unwrap()
                .iter()
                .filter(|commit| &commit.thread_id == thread_id)
                .flat_map(|commit| commit.messages.iter().cloned())
                .collect()
        }

        fn resume_ticket(&self, _run_id: &RunId) -> Option<ResumeTicket> {
            None
        }

        fn open_wait_for_thread(&self, _thread_id: &ThreadId) -> Option<(RunId, ResumeTicket)> {
            None
        }

        fn run(&self, run_id: &RunId) -> Option<RunRecord> {
            self.commits
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|commit| commit.run_id() == run_id)
                .map(|commit| RunRecord {
                    id: run_id.clone(),
                    thread_id: commit.thread_id.clone(),
                    state: commit.run_state(),
                })
        }

        fn latest_run(&self, thread_id: &ThreadId) -> Option<RunRecord> {
            self.commits
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|commit| &commit.thread_id == thread_id)
                .map(|commit| RunRecord {
                    id: commit.run_id().clone(),
                    thread_id: thread_id.clone(),
                    state: commit.run_state(),
                })
        }

        fn run_state(&self, run_id: &RunId) -> Option<RunState> {
            self.commits
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|commit| commit.run_id() == run_id)
                .map(ThreadCommit::run_state)
        }

        fn committed_state(&self, thread_id: &ThreadId) -> Vec<StateCommand> {
            self.commits
                .lock()
                .unwrap()
                .iter()
                .filter(|commit| &commit.thread_id == thread_id)
                .flat_map(|commit| commit.state.iter().cloned())
                .collect()
        }
    }

    #[async_trait]
    impl RunExecutor for World {
        fn capabilities_for_activation(
            &self,
            _activation: &awaken_runtime_contract::RunActivation,
        ) -> awaken_runtime_contract::execution::Result<
            awaken_runtime_contract::execution::ExecutorCapabilities,
        > {
            // Fixed scripted Goal world; capability observation does not drive its controller.
            Ok(self.capabilities())
        }

        async fn execute(
            &self,
            activation: RunActivation,
            _context: RuntimeRunContext,
        ) -> awaken_runtime_contract::execution::Result<RunState> {
            self.executions.fetch_add(1, Ordering::SeqCst);
            let run_id = activation.run_id.clone();
            let state = self
                .states
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(RunState::Ended(EndCause::NaturalEnd));
            let mut messages = activation.input;
            if state == RunState::Ended(EndCause::NaturalEnd) {
                let reply = self
                    .replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| "done".into());
                messages.push(Message::text(
                    MessageId(format!("{}/reply", activation.run_id.0)),
                    Role::Assistant,
                    reply,
                ));
            }
            self.commit(ThreadCommit::assemble(
                activation.thread_id,
                match &state {
                    RunState::Ended(cause) => {
                        awaken_agent_contract::thread::commit::staged::RunDisposition::ended(
                            activation.run_id,
                            cause.clone(),
                        )
                    }
                    RunState::Awaiting => return Ok(RunState::Awaiting),
                    RunState::Running => {
                        awaken_agent_contract::thread::commit::staged::RunDisposition::running(
                            activation.run_id,
                        )
                    }
                },
                false,
                messages,
                Vec::new(),
                Vec::new(),
            ))
            .await
            .map_err(|error| {
                awaken_runtime_contract::execution::Error::Execution(error.to_string())
            })?;
            let mut lost_response = self.lost_response_after_commit.lock().unwrap();
            if lost_response.as_ref() == Some(&run_id) {
                *lost_response = None;
                return Err(awaken_runtime_contract::execution::Error::Execution(
                    "simulated response loss after committed Run".into(),
                ));
            }
            Ok(state)
        }
    }

    #[async_trait]
    impl OutcomeRuns for World {
        async fn settlement(
            &self,
            run_id: &RunId,
        ) -> awaken_runtime_contract::execution::Result<RunSettlement> {
            self.settlement_reads.lock().unwrap().push(run_id.clone());
            Ok(*self.settlement.lock().unwrap())
        }
    }

    fn binding() -> Binding {
        binding_named("worker", "grader")
    }

    fn binding_named(worker: &str, grader: &str) -> Binding {
        Binding {
            worker: awaken_runtime_contract::ExecutableAgentSnapshot::builder(worker)
                .model(awaken_runtime_contract::resolved::ModelBinding::new(
                    "test", "model", "native",
                ))
                .build(),
            grader: awaken_runtime_contract::ExecutableAgentSnapshot::builder(grader)
                .model(awaken_runtime_contract::resolved::ModelBinding::new(
                    "test", "model", "native",
                ))
                .build(),
        }
    }

    struct SnapshotGrader {
        seen: Mutex<Vec<String>>,
    }

    struct RangeGrader;

    struct RecordingWindowGrader {
        seen: Mutex<Vec<GradingInput>>,
    }

    /// A fixed, recognizable cost for the deterministic Judge double, so a test
    /// can tell a report that carried the Judge's observed usage from one that
    /// defaulted it.
    const RANGE_GRADER_USAGE: awaken_agent_contract::audit::model_request::TokenUsage =
        awaken_agent_contract::audit::model_request::TokenUsage {
            prompt_tokens: 41,
            completion_tokens: 5,
            cache_read_tokens: 2,
            cache_creation_tokens: 0,
        };

    #[async_trait]
    impl Grader for RangeGrader {
        async fn grade(
            &self,
            _snapshot: &awaken_runtime_contract::ExecutableAgentSnapshot,
            input: &GradingInput,
        ) -> Result<Grade, GraderError> {
            let deliverable = input
                .transcript
                .iter()
                .map(Message::text_content)
                .collect::<Vec<_>>()
                .join("\n");
            Ok(Grade {
                decision: if deliverable.contains(&input.rubric.0) {
                    GradeDecision::Satisfied
                } else {
                    GradeDecision::NeedsRevision
                },
                explanation: "deterministic test grade".into(),
                usage: Some(RANGE_GRADER_USAGE),
            })
        }
    }

    #[async_trait]
    impl Grader for RecordingWindowGrader {
        async fn grade(
            &self,
            _snapshot: &awaken_runtime_contract::ExecutableAgentSnapshot,
            input: &GradingInput,
        ) -> Result<Grade, GraderError> {
            self.seen.lock().unwrap().push(input.clone());
            Ok(Grade {
                decision: GradeDecision::Satisfied,
                explanation: "recorded".into(),
                usage: None,
            })
        }
    }

    #[async_trait]
    impl Grader for SnapshotGrader {
        async fn grade(
            &self,
            snapshot: &awaken_runtime_contract::ExecutableAgentSnapshot,
            _input: &GradingInput,
        ) -> Result<Grade, GraderError> {
            self.seen
                .lock()
                .unwrap()
                .push(snapshot.root_agent_id.0.clone());
            Ok(Grade {
                decision: GradeDecision::Satisfied,
                explanation: "pinned snapshot used".into(),
                usage: None,
            })
        }
    }

    async fn drive(world: &World, max_iterations: u32) -> Result<Report, Error> {
        drive_with_grader(world, max_iterations, &RangeGrader).await
    }

    async fn drive_with_grader(
        world: &World,
        max_iterations: u32,
        grader: &dyn Grader,
    ) -> Result<Report, Error> {
        let thread = ThreadId("worker-thread".into());
        Controller::new(
            &thread,
            world,
            world,
            world,
            world,
            RuntimeRunContext::new(),
            grader,
        )
        .define_or_resume(
            Id("outcome-1".into()),
            Definition {
                description: "ship".into(),
                rubric: Rubric("FINAL".into()),
                max_iterations,
            },
            binding(),
        )
        .await
    }

    #[tokio::test]
    async fn controller_drives_satisfaction_revision_and_acknowledgment() {
        let satisfied = World::new(&["FINAL"]);
        let report = drive(&satisfied, 3).await.unwrap();
        assert_eq!(report.iterations.len(), 1);
        assert_eq!(report.iterations[0].result, EvaluationResult::Satisfied);
        // What grading cost belongs to the round it graded. The report is the
        // only place a caller can read it, so every graded round must carry the
        // Grade's own observation rather than a report-wide total.
        assert_eq!(report.iterations[0].usage, Some(RANGE_GRADER_USAGE));

        let revised = World::new(&["draft", "FINAL"]);
        let report = drive(&revised, 3).await.unwrap();
        assert_eq!(
            report
                .iterations
                .iter()
                .map(|iteration| iteration.result)
                .collect::<Vec<_>>(),
            vec![EvaluationResult::NeedsRevision, EvaluationResult::Satisfied]
        );
        assert!(
            report
                .iterations
                .iter()
                .all(|iteration| iteration.usage == Some(RANGE_GRADER_USAGE)),
            "each graded round reports the Judge Run that graded it"
        );

        let exhausted = World::new(&["draft", "acknowledged"]);
        let report = drive(&exhausted, 1).await.unwrap();
        assert_eq!(
            report.iterations[0].result,
            EvaluationResult::MaxIterationsReached
        );
        assert!(
            report.iterations[0]
                .messages
                .iter()
                .any(|message| message.text_content() == "acknowledged")
        );
    }

    #[tokio::test]
    async fn only_durable_closed_admission_fails_the_worker_owned_head() {
        use awaken_runtime_contract::diagnostic::{
            RunAdmissionDisposition, RunAdmissionFailure, RuntimeDiagnostic, RuntimeErrorKind,
        };
        struct AdmissionExecutor<'a> {
            world: &'a World,
            target: RunId,
            disposition: Option<RunAdmissionDisposition>,
        }
        #[async_trait]
        impl RunExecutor for AdmissionExecutor<'_> {
            fn capabilities_for_activation(
                &self,
                activation: &awaken_runtime_contract::RunActivation,
            ) -> awaken_runtime_contract::execution::Result<
                awaken_runtime_contract::execution::ExecutorCapabilities,
            > {
                // The admission fixture adds no executor route; preserve its original World capability read.
                self.world.capabilities_for_activation(activation)
            }

            async fn execute(
                &self,
                activation: RunActivation,
                context: RuntimeRunContext,
            ) -> awaken_runtime_contract::execution::Result<RunState> {
                if activation.run_id != self.target {
                    return self.world.execute(activation, context).await;
                }
                let message = "Session list-cost budget has been reached";
                match self.disposition {
                    Some(disposition) => Err(RuntimeDiagnostic::new(
                        RuntimeErrorKind::Unavailable,
                        "budget_reached",
                        RunAdmissionFailure::new(disposition, std::io::Error::other(message)),
                    )
                    .into()),
                    None => Err(awaken_runtime_contract::execution::Error::Execution(
                        message.into(),
                    )),
                }
            }
        }
        #[async_trait]
        impl OutcomeRuns for AdmissionExecutor<'_> {
            async fn settlement(
                &self,
                run_id: &RunId,
            ) -> awaken_runtime_contract::execution::Result<RunSettlement> {
                self.world.settlement(run_id).await
            }
        }
        // Cause/effect graph: C1 initial/revision/ACK acquisition; C2 typed
        // durable Closed, typed Deferred, or same-text provider failure. E1
        // only Closed commits existing Errored(WorkerFailed) and clears active;
        // E2 Deferred/provider retain the exact active phase/version; E3 no
        // target Run, grading or fake completion is authored by admission.
        // Rules E1a..c x Closed=>E1+E3; E2a..c x Deferred/provider=>E2+E3.
        // Original provider lost-ACK-response assertions remain in their test.
        for phase in 0..3 {
            for disposition in [
                Some(RunAdmissionDisposition::Closed),
                Some(RunAdmissionDisposition::Deferred),
                None,
            ] {
                let world = World::new(&["draft"]);
                let thread = ThreadId("admission-worker".into());
                let id = Id("admission-outcome".into());
                let target = match phase {
                    0 => worker_run_id(&id, 0),
                    1 => worker_run_id(&id, 1),
                    _ => acknowledgment_run_id(&id),
                };
                let executor = AdmissionExecutor {
                    world: &world,
                    target: target.clone(),
                    disposition,
                };
                let grader = RangeGrader;
                let controller = Controller::new(
                    &thread,
                    &world,
                    &world,
                    &world,
                    &executor,
                    RuntimeRunContext::new(),
                    &grader,
                );
                controller
                    .prepare(
                        id.clone(),
                        Definition::new("ship", "FINAL", if phase == 2 { 1 } else { 3 }).unwrap(),
                        binding(),
                    )
                    .await
                    .unwrap();
                let error = controller
                    .resume_active()
                    .await
                    .expect_err("selected acquisition refuses");
                let state = ThreadOutcomeState::new(&thread, &world, &world);
                let aggregate = state.load(&id).await.unwrap();
                let before_error_version = if phase == 0 { 1 } else { 3 };
                if disposition == Some(RunAdmissionDisposition::Closed) {
                    assert!(
                        matches!(
                            aggregate.state.phase,
                            Phase::Errored {
                                failure: ExecutionFailure::WorkerFailed(_)
                            }
                        ),
                        "E1"
                    );
                    assert_eq!(
                        aggregate.state.version,
                        before_error_version + 1,
                        "E1 one head CAS"
                    );
                    assert!(state.active().await.unwrap().is_none(), "E1 clears pointer");
                    assert!(
                        matches!(error, Error::Execution(ExecutionFailure::WorkerFailed(_))),
                        "E1 stored failure vocabulary"
                    );
                } else {
                    assert_eq!(
                        aggregate.state.version, before_error_version,
                        "E2 error is a head stutter"
                    );
                    assert!(
                        state.active().await.unwrap().is_some(),
                        "E2 retained active"
                    );
                    if disposition.is_some() {
                        assert!(
                            matches!(error, Error::Admission(_)),
                            "E2 original typed source"
                        );
                    } else {
                        assert!(
                            matches!(error, Error::Execution(_)),
                            "E2 provider mapping unchanged"
                        );
                    }
                }
                assert!(world.run_state(&target).is_none(), "E3 no fabricated Run");
                assert_eq!(
                    world.executions.load(Ordering::SeqCst),
                    usize::from(phase != 0),
                    "E3 prior Worker only"
                );
            }
        }
    }

    struct PartitionedGrader<'a>(&'a World);

    #[async_trait]
    impl Grader for PartitionedGrader<'_> {
        async fn grade(
            &self,
            snapshot: &ExecutableAgentSnapshot,
            input: &GradingInput,
        ) -> Result<Grade, GraderError> {
            crate::grader::AgentGrader::new(self.0, self.0, RuntimeRunContext::new())
                .grade(snapshot, input)
                .await
        }
    }

    struct RefusingGrader(GraderError);

    #[async_trait]
    impl Grader for RefusingGrader {
        async fn grade(
            &self,
            _snapshot: &ExecutableAgentSnapshot,
            _input: &GradingInput,
        ) -> Result<Grade, GraderError> {
            Err(self.0.clone())
        }
    }

    #[tokio::test]
    async fn judge_fault_uses_the_same_durable_cancel_verdict_across_commit_partitions() {
        // C1 Judge committed Error/Indeterminate on its OWN Thread partition;
        // C2 the same dispatch authority records cancel=true/false. E1 true
        // interrupts the Outcome; E2 false retains GraderUnavailable; E3 the
        // original Judge fault stays committed exactly once, with no retry.
        // J1/J2={Error,Indeterminate}+true=>E1+E3;
        // J3/J4={Error,Indeterminate}+false=>E2+E3. The root reader deliberately
        // cannot read the Judge: typed RunFault carries the one committed fact.
        let id = grader_run_id(&Id("outcome-1".into()), 0);
        for cause in [
            EndCause::Indeterminate,
            EndCause::Error(awaken_agent_contract::agent::run::Failure::CapabilityBound),
        ] {
            for cancelled in [false, true] {
                let root = World::new(&["draft"]).with_settlement(RunSettlement::Settled {
                    cancellation_requested: cancelled,
                });
                let fault = RunState::Ended(cause.clone());
                let judge = World::new(&[]).with_states(vec![fault.clone()]);
                let grader = PartitionedGrader(&judge);
                let result = drive_with_grader(&root, 3, &grader).await;
                if cancelled {
                    assert_eq!(
                        result.unwrap().iterations.last().unwrap().result,
                        EvaluationResult::Interrupted,
                        "J1/J2"
                    );
                    let thread = ThreadId("worker-thread".into());
                    let committed = Controller::committed_projection_from_state(
                        &ThreadOutcomeState::new(&thread, &root, &root),
                        &Id("outcome-1".into()),
                    )
                    .await
                    .unwrap();
                    assert!(
                        matches!(committed, Some(CommittedOutcome::Completed(report))
                        if report.iterations.last().unwrap().result == EvaluationResult::Interrupted),
                        "terminal replay uses the existing committed projection"
                    );
                } else {
                    assert!(
                        matches!(
                            result,
                            Err(Error::Execution(ExecutionFailure::GraderUnavailable(_)))
                        ),
                        "J3/J4"
                    );
                }
                assert_eq!(root.run_state(&id), None, "the root owns no Judge commit");
                assert_eq!(judge.run_state(&id), Some(fault), "E3 original Run fault");
                assert_eq!(
                    judge.executions.load(Ordering::SeqCst),
                    1,
                    "E3 no execution replay"
                );
                assert_eq!(
                    judge.commits.lock().unwrap().len(),
                    1,
                    "E3 one Run fault commit"
                );
                assert_eq!(
                    *root.settlement_reads.lock().unwrap(),
                    vec![id.clone()],
                    "only the exact Judge settlement is read"
                );
            }
        }
    }

    #[tokio::test]
    async fn unsettled_judge_fault_defers_then_interrupts_without_reexecuting_the_judge() {
        // J5 C={committed Judge fault, dispatch settlement unavailable yet} =>
        // E={WorkerRunning for that exact Judge, Outcome remains active, no
        // permanent failure}; J6 after that same settlement becomes cancel=true
        // => Interrupted, same fault, no replay and no additional Run commit.
        let root = World::new(&["draft"]).with_settlement(RunSettlement::Unsettled);
        let fault = RunState::Ended(EndCause::Indeterminate);
        let judge = World::new(&[]).with_states(vec![fault.clone()]);
        let grader = PartitionedGrader(&judge);
        let id = grader_run_id(&Id("outcome-1".into()), 0);
        let result = drive_with_grader(&root, 3, &grader).await;
        assert!(
            matches!(result, Err(Error::WorkerRunning { run_id }) if run_id == id),
            "J5"
        );
        let thread = ThreadId("worker-thread".into());
        let active = ThreadOutcomeState::new(&thread, &root, &root)
            .active()
            .await
            .unwrap();
        assert!(
            matches!(active.unwrap().state.phase, Phase::Evaluating { .. }),
            "J5 active"
        );
        *root.settlement.lock().unwrap() = RunSettlement::Settled {
            cancellation_requested: true,
        };
        let report = drive_with_grader(&root, 3, &grader).await.unwrap();
        assert_eq!(
            report.iterations.last().unwrap().result,
            EvaluationResult::Interrupted,
            "J6"
        );
        assert_eq!(
            judge.run_state(&id),
            Some(fault),
            "J6 original fault preserved"
        );
        assert_eq!(judge.executions.load(Ordering::SeqCst), 1, "J6 no replay");
        assert_eq!(judge.commits.lock().unwrap().len(), 1, "J6 no new fault");
    }

    #[tokio::test]
    async fn foreign_or_nonfault_judge_evidence_never_reads_cancellation_authority() {
        // J7 foreign Run id + fault; J8 exact id + nonfault (NaturalEnd,
        // Running, Awaiting, Cancelled) => typed domain refusal BEFORE any
        // settlement read. A custom Grader cannot interrupt from a foreign Run
        // or turn a valid natural result into a fault payload.
        let id = grader_run_id(&Id("outcome-1".into()), 0);
        let mut payloads = vec![(
            RunId("foreign".into()),
            RunState::Ended(EndCause::Indeterminate),
        )];
        payloads.extend(
            [
                RunState::Ended(EndCause::NaturalEnd),
                RunState::Running,
                RunState::Awaiting,
                RunState::Ended(EndCause::Cancelled),
            ]
            .map(|state| (id.clone(), state)),
        );
        for (run_id, state) in payloads {
            let root = World::new(&["draft"]).with_settlement(RunSettlement::Settled {
                cancellation_requested: true,
            });
            let result = drive_with_grader(
                &root,
                3,
                &RefusingGrader(GraderError::RunFault { run_id, state }),
            )
            .await;
            assert!(matches!(result, Err(Error::Domain(_))), "J7/J8 fail closed");
            assert!(
                root.settlement_reads.lock().unwrap().is_empty(),
                "J7/J8 no foreign read"
            );
        }
    }

    #[tokio::test]
    async fn natural_invalid_grade_and_prerun_refusal_keep_their_original_failures() {
        // J9 natural committed Judge + invalid JSON + even a later cancel fact
        // => InvalidGraderOutput, no settlement read. J10 a pre-Run execution
        // refusal with no committed Judge => GraderUnavailable, no invented
        // fault/cancel lookup. NaturalEnd and absence are distinct from faults.
        let root = World::new(&["draft"]).with_settlement(RunSettlement::Settled {
            cancellation_requested: true,
        });
        let judge = World::new(&["not-json"]);
        let result = drive_with_grader(&root, 3, &PartitionedGrader(&judge)).await;
        assert!(
            matches!(
                result,
                Err(Error::Execution(ExecutionFailure::InvalidGraderOutput(_)))
            ),
            "J9"
        );
        assert!(
            root.settlement_reads.lock().unwrap().is_empty(),
            "J9 no cancel lookup"
        );
        assert_eq!(
            judge.run_state(&grader_run_id(&Id("outcome-1".into()), 0)),
            Some(RunState::Ended(EndCause::NaturalEnd)),
            "J9 natural truth remains natural"
        );
        let root = World::new(&["draft"]);
        let result = drive_with_grader(
            &root,
            3,
            &RefusingGrader(GraderError::Execution("refused before Run".into())),
        )
        .await;
        assert!(
            matches!(result,
            Err(Error::Execution(ExecutionFailure::GraderUnavailable(ref reason)))
                if reason == "refused before Run"),
            "J10"
        );
        assert!(
            root.settlement_reads.lock().unwrap().is_empty(),
            "J10 no invented fault"
        );
    }

    #[tokio::test]
    async fn interrupted_worker_fault_ends_the_outcome_interrupted_from_its_settlement() {
        // Drive-loop rows of `run_settlement::classify_run` over a committed
        // Worker fault. R3/R4: the settled cancel request makes the Outcome
        // interrupted with no Outcome failure (the Run's own committed fault is
        // the lifecycle's to publish). R6: no request keeps WorkerFailed. F2:
        // an unsettled delivery yields WorkerRunning, commits nothing and
        // leaves the Outcome active; once settled, the next drive is R3.
        async fn drive(
            world: &World,
            outcome: &str,
        ) -> (Result<Report, Error>, Option<CommittedOutcome>) {
            let grader = RangeGrader;
            let thread = ThreadId(format!("{outcome}-worker"));
            let id = Id(outcome.into());
            let controller = Controller::new(
                &thread,
                world,
                world,
                world,
                world,
                RuntimeRunContext::new(),
                &grader,
            );
            let result = controller
                .define_or_resume(
                    id.clone(),
                    Definition::new("ship", "FINAL", 3).unwrap(),
                    binding(),
                )
                .await;
            let projection = controller.committed_projection(&id).await.unwrap();
            (result, projection)
        }
        for (rule, state) in [
            ("R3", RunState::Ended(EndCause::Indeterminate)),
            (
                "R4",
                RunState::Ended(EndCause::Error(
                    awaken_agent_contract::agent::run::Failure::CapabilityBound,
                )),
            ),
        ] {
            let world = World::new(&[])
                .with_states(vec![state.clone()])
                .with_settlement(RunSettlement::Settled {
                    cancellation_requested: true,
                });
            let (result, projection) = drive(&world, &format!("settled-cancel-{rule}")).await;
            let report = result.expect(rule);
            assert_eq!(
                report.iterations.last().map(|cycle| cycle.result),
                Some(EvaluationResult::Interrupted),
                "{rule}"
            );
            assert!(
                matches!(projection, Some(CommittedOutcome::Completed(_))),
                "{rule} no Outcome failure"
            );
            assert_eq!(world.executions.load(Ordering::SeqCst), 1, "{rule}");
        }

        let plain = World::new(&[]).with_states(vec![RunState::Ended(EndCause::Indeterminate)]);
        let (result, projection) = drive(&plain, "settled-plain").await;
        assert!(
            matches!(
                result,
                Err(Error::Execution(ExecutionFailure::WorkerFailed(_)))
            ),
            "R6"
        );
        assert!(
            matches!(projection, Some(CommittedOutcome::Errored { .. })),
            "R6"
        );

        let pending = World::new(&[])
            .with_states(vec![RunState::Ended(EndCause::Indeterminate)])
            .with_settlement(RunSettlement::Unsettled);
        let (result, projection) = drive(&pending, "unsettled").await;
        assert!(
            matches!(result, Err(Error::WorkerRunning { .. })),
            "F2 no verdict before settlement"
        );
        assert_eq!(projection, None, "F2 the Outcome stays active");
        *pending.settlement.lock().unwrap() = RunSettlement::Settled {
            cancellation_requested: true,
        };
        let (result, _) = drive(&pending, "unsettled").await;
        assert_eq!(
            result
                .expect("F2 then R3")
                .iterations
                .last()
                .map(|cycle| cycle.result),
            Some(EvaluationResult::Interrupted),
            "F2 then R3"
        );
        assert_eq!(
            pending.executions.load(Ordering::SeqCst),
            1,
            "F2 the settled Run is classified, never executed again"
        );
    }

    #[test]
    fn interrupted_report_owns_one_terminal_cycle() {
        // Cause/effect graph: C1 no Grade exists; C2 prior Grades end before the
        // interrupted State iteration (Worker/Judge is active); C3 the last Grade
        // has the same iteration (acknowledgment is active). Effects: E1 emit an
        // interrupted current cycle; E2 preserve prior needs_revision cycles; E3
        // replace the acknowledgment cycle's provisional max result; E4 expose
        // exactly one terminal result with unique, increasing iteration indexes.
        // Constraint: final acknowledgment is a distinct phase, not another
        // evaluation cycle, while Worker/Judge cancellation interrupts a cycle
        // with no Grade.
        //
        // | Rule | Grade relation to State | Public report                       |
        // | R1   | none                    | [0 interrupted]                     |
        // | R2   | last < current          | [0 needs_revision, 1 interrupted]   |
        // | R3   | last == current at cap  | [0 interrupted], no max/new cycle  |
        let interrupted =
            |max_iterations: u32, iteration: u32, evaluations: Vec<Evaluation>| Aggregate {
                definition: Definition::new("ship", "FINAL", max_iterations).unwrap(),
                binding: binding(),
                state: State {
                    outcome_id: Id("interrupted-report".into()),
                    phase: Phase::Completed {
                        result: EvaluationResult::Interrupted,
                    },
                    iteration,
                    transcript_cursor: 0,
                    version: 1,
                },
                evaluations,
            };
        let evaluation = |iteration| Evaluation {
            iteration,
            worker_run_id: RunId(format!("worker-{iteration}")),
            grader_run_id: RunId(format!("grader-{iteration}")),
            message_start: 0,
            message_end: 0,
            grade: Grade {
                decision: GradeDecision::NeedsRevision,
                explanation: "revise".into(),
                usage: None,
            },
        };

        let before_grade = report_from(&interrupted(1, 0, Vec::new()), &[]).unwrap();
        assert_eq!(
            before_grade
                .iterations
                .iter()
                .map(|item| (item.iteration, item.result))
                .collect::<Vec<_>>(),
            vec![(0, EvaluationResult::Interrupted)],
            "R1/E1+E4"
        );

        let during_next_cycle = report_from(&interrupted(2, 1, vec![evaluation(0)]), &[]).unwrap();
        assert_eq!(
            during_next_cycle
                .iterations
                .iter()
                .map(|item| (item.iteration, item.result))
                .collect::<Vec<_>>(),
            vec![
                (0, EvaluationResult::NeedsRevision),
                (1, EvaluationResult::Interrupted),
            ],
            "R2/E1+E2+E4"
        );

        let during_ack = report_from(&interrupted(1, 0, vec![evaluation(0)]), &[]).unwrap();
        assert_eq!(
            during_ack
                .iterations
                .iter()
                .map(|item| (item.iteration, item.result))
                .collect::<Vec<_>>(),
            vec![(0, EvaluationResult::Interrupted)],
            "R3/E3+E4"
        );
    }

    #[test]
    fn committed_failure_source_run_follows_the_phase_owner() {
        // Cause/effect graph: C1 Worker infrastructure failure occurs before a
        // Grade; C2 the final acknowledgment fails after a same-iteration
        // needs_revision Grade reaches the cap; C3 the Grader execution/schema
        // fails; C4 persistence fails without an ordinary execution Run.
        // Effects: E1 use the stable Worker Run; E2 use the one acknowledgment
        // Run; E3 use the stable Grader Run; E4 expose no source Run. Constraint:
        // this derivation consumes only the committed aggregate identities—an
        // adapter never parses a RunId or stores another ownership fact.
        //
        // | Rule | Failure/stage                     | source_run_id |
        // | R1   | C1 Worker, no same-cycle cap Grade | worker/0      |
        // | R2   | C2 Worker, same-cycle cap Grade    | ack           |
        // | R3   | C3 Grader execution or schema      | grader/0      |
        // | R4   | C4 Persistence                     | None          |
        let outcome_id = Id("failure-source".into());
        let aggregate = |max_iterations, evaluations| Aggregate {
            definition: Definition::new("ship", "FINAL", max_iterations).unwrap(),
            binding: binding(),
            state: State {
                outcome_id: outcome_id.clone(),
                phase: Phase::Errored {
                    failure: ExecutionFailure::Persistence("fixture".into()),
                },
                iteration: 0,
                transcript_cursor: 0,
                version: 1,
            },
            evaluations,
        };
        let capped_grade = Evaluation {
            iteration: 0,
            worker_run_id: worker_run_id(&outcome_id, 0),
            grader_run_id: grader_run_id(&outcome_id, 0),
            message_start: 0,
            message_end: 0,
            grade: Grade {
                decision: GradeDecision::NeedsRevision,
                explanation: "revise".into(),
                usage: None,
            },
        };

        assert_eq!(
            failure_source_run_id(
                &aggregate(1, Vec::new()),
                &ExecutionFailure::WorkerFailed("worker".into()),
            ),
            Some(worker_run_id(&outcome_id, 0)),
            "R1/E1"
        );
        assert_eq!(
            failure_source_run_id(
                &aggregate(1, vec![capped_grade]),
                &ExecutionFailure::WorkerFailed("ack".into()),
            ),
            Some(acknowledgment_run_id(&outcome_id)),
            "R2/E2"
        );
        for failure in [
            ExecutionFailure::GraderUnavailable("provider".into()),
            ExecutionFailure::InvalidGraderOutput("schema".into()),
        ] {
            assert_eq!(
                failure_source_run_id(&aggregate(2, Vec::new()), &failure),
                Some(grader_run_id(&outcome_id, 0)),
                "R3/E3"
            );
        }
        assert_eq!(
            failure_source_run_id(
                &aggregate(2, Vec::new()),
                &ExecutionFailure::Persistence("store".into()),
            ),
            None,
            "R4/E4"
        );
    }

    #[test]
    fn run_capability_decides_whether_a_controller_may_touch_runs() {
        let world = World::new(&[]);
        assert!(
            RunCapability::Executing(&world).runs().is_ok(),
            "X1: an executing controller reaches its Run port"
        );
        assert!(
            matches!(
                RunCapability::Preparation.runs(),
                Err(Error::Domain(message)) if message == "Outcome preparation cannot execute a Run"
            ),
            "X2: a preparation controller refuses every Run"
        );
    }

    #[tokio::test]
    async fn awaiting_worker_is_an_external_boundary_not_a_business_failure() {
        let world = World::new(&[]).with_states(vec![RunState::Awaiting]);
        assert!(matches!(
            drive(&world, 2).await,
            Err(Error::WorkerAwaiting { .. })
        ));
    }

    #[tokio::test]
    async fn embedded_controller_resumes_without_any_server_application() {
        let world = World::new(&["FINAL"]).with_states(vec![
            RunState::Awaiting,
            RunState::Ended(EndCause::NaturalEnd),
        ]);
        let thread = ThreadId("embedded-worker".into());
        let grader = RangeGrader;
        let controller = Controller::new(
            &thread,
            &world,
            &world,
            &world,
            &world,
            RuntimeRunContext::new(),
            &grader,
        );

        // Standalone cause/effect decision table: S1 no active aggregate ->
        // `resume_active=None`; S2 valid definition + executor Awaiting -> typed
        // external boundary with durable active state; S3 embedding resolves that
        // boundary through the same Run port -> resume from Thread truth and
        // complete; S4 resume after completion -> None. No Server/Managed type,
        // store, route, or process registry participates in any rule.
        // Constraints/invariants: the embedded controller depends only on its
        // declared ports and committed Thread truth; it cannot require Server state.
        assert!(controller.resume_active().await.unwrap().is_none());
        assert!(matches!(
            controller
                .define_or_resume(
                    Id("embedded-outcome".into()),
                    Definition::new("ship", "FINAL", 2).unwrap(),
                    binding(),
                )
                .await,
            Err(Error::WorkerAwaiting { .. })
        ));
        let report = controller.resume_active().await.unwrap().unwrap();
        assert_eq!(report.iterations[0].result, EvaluationResult::Satisfied);
        assert!(controller.resume_active().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn committed_projection_reads_only_terminal_snapshot_truth() {
        // Cause/effect graph: C1 the requested id is absent; C2 its aggregate
        // exists but is active; C3 it completed; C4 it committed Errored after
        // a Worker failure. Effects: E1 C1/C2 return None; E2 C3 returns the
        // same report as the drive; E3 C4 returns the typed failure and exact
        // source Run; E4 every query leaves commits/executions unchanged.
        // Decision table: Q1=C1=>E1+E4, Q2=C2=>E1+E4,
        // Q3=C3=>E2+E4, Q4=C4=>E3+E4.
        // Constraints/invariants: projection is read-only and terminal snapshot
        // truth is the sole source for completed or errored outcomes.
        let world = World::new(&["FINAL"]);
        let thread = ThreadId("committed-report-worker".into());
        let grader = RangeGrader;
        let definition = Definition::new("ship", "FINAL", 2).unwrap();
        let outcome_id = Id("committed-report".into());
        let controller = Controller::new(
            &thread,
            &world,
            &world,
            &world,
            &world,
            RuntimeRunContext::new(),
            &grader,
        );

        let before = world.executions.load(Ordering::SeqCst);
        assert!(
            controller
                .committed_projection(&Id("missing".into()))
                .await
                .unwrap()
                .is_none(),
            "Q1/E1"
        );
        assert_eq!(world.executions.load(Ordering::SeqCst), before, "Q1/E4");

        controller
            .prepare(outcome_id.clone(), definition, binding())
            .await
            .unwrap();
        let prepared_commits = world.commits.lock().unwrap().len();
        assert!(
            controller
                .committed_projection(&outcome_id)
                .await
                .unwrap()
                .is_none(),
            "Q2/E1"
        );
        assert_eq!(
            world.commits.lock().unwrap().len(),
            prepared_commits,
            "Q2/E4"
        );

        let driven = controller
            .resume_active()
            .await
            .unwrap()
            .expect("Q3 terminal report");
        let terminal_commits = world.commits.lock().unwrap().len();
        let terminal_executions = world.executions.load(Ordering::SeqCst);
        let restarted = Controller::new(
            &thread,
            &world,
            &world,
            &world,
            &world,
            RuntimeRunContext::new(),
            &grader,
        );
        assert_eq!(
            restarted.committed_projection(&outcome_id).await.unwrap(),
            Some(CommittedOutcome::Completed(driven)),
            "Q3/E2"
        );
        assert_eq!(
            world.commits.lock().unwrap().len(),
            terminal_commits,
            "Q3/E4"
        );
        assert_eq!(
            world.executions.load(Ordering::SeqCst),
            terminal_executions,
            "Q3/E4"
        );

        let failed_world = World::new(&[]).with_states(vec![RunState::Ended(EndCause::Stopped(
            "provider rejected the request".into(),
        ))]);
        let failed_thread = ThreadId("committed-failure-worker".into());
        let failed_id = Id("committed-failure".into());
        let failed = Controller::new(
            &failed_thread,
            &failed_world,
            &failed_world,
            &failed_world,
            &failed_world,
            RuntimeRunContext::new(),
            &grader,
        );
        assert!(matches!(
            failed
                .define_or_resume(
                    failed_id.clone(),
                    Definition::new("ship", "FINAL", 1).unwrap(),
                    binding(),
                )
                .await,
            Err(Error::Execution(ExecutionFailure::WorkerFailed(_)))
        ));
        let failed_commits = failed_world.commits.lock().unwrap().len();
        let failed_executions = failed_world.executions.load(Ordering::SeqCst);
        let Some(CommittedOutcome::Errored {
            failure,
            source_run_id,
        }) = failed.committed_projection(&failed_id).await.unwrap()
        else {
            panic!("Q4/E3 expected committed infrastructure failure");
        };
        assert_eq!(failure.code(), "outcome_worker_failed", "Q4/E3");
        assert!(
            failure.message().contains("provider rejected the request"),
            "Q4/E3"
        );
        assert_eq!(source_run_id, Some(worker_run_id(&failed_id, 0)), "Q4/E3");
        assert_eq!(
            failed_world.commits.lock().unwrap().len(),
            failed_commits,
            "Q4/E4"
        );
        assert_eq!(
            failed_world.executions.load(Ordering::SeqCst),
            failed_executions,
            "Q4/E4"
        );
    }

    /// Prepare cause/effect graph: C1 no Outcome has the stable id; C2 the exact
    /// active id/definition is replayed; C3 another id is already active; C4
    /// the same active id carries another definition; C5 the exact stable
    /// aggregate is terminal; C6 a terminal aggregate's definition differs.
    /// The newly resolved binding is deliberately not a
    /// replay axis: Thread state owns the frozen binding across configuration
    /// changes. Effects: E1 persist one Defined
    /// aggregate; E2 exact replay; E3 return retryable Busy without another
    /// commit; E4 reject identity reuse with another definition; E5 prepare
    /// executes no Worker/Grader Run; E6 terminal crash replay accepts the same
    /// command without recreating an active aggregate. Decision table:
    /// O1=C1=>E1+E5, O2=C2=>E2+E5, O3=C3=>E3+E5,
    /// O4=C4=>E4+E5, O5=C5=>E6+E5, O6=C6=>E4+E5.
    /// Constraints/invariants: a stable id freezes its definition/binding once;
    /// prepare never executes Worker or Grader work and replay mints no commit.
    #[tokio::test]
    async fn prepare_is_durable_idempotent_and_execution_free() {
        let world = World::new(&["FINAL"]);
        let thread = ThreadId("prepare-worker".into());
        let grader = RangeGrader;
        let controller = Controller::new(
            &thread,
            &world,
            &world,
            &world,
            &world,
            RuntimeRunContext::new(),
            &grader,
        );
        let definition = Definition::new("ship", "FINAL", 2).unwrap();
        let pinned = binding_named("worker-v1", "grader-v1");
        let stable = Id("prepared-outcome".into());
        controller
            .prepare(stable.clone(), definition.clone(), pinned.clone())
            .await
            .expect("O1 prepare");
        let active = ThreadOutcomeState::new(&thread, &world, &world)
            .active()
            .await
            .unwrap()
            .expect("O1 active");
        assert!(matches!(active.state.phase, Phase::Defined), "O1/E1");
        assert_eq!(world.executions.load(Ordering::SeqCst), 0, "O1/E4");

        controller
            .prepare(
                stable.clone(),
                definition.clone(),
                binding_named("worker-v2", "grader-v2"),
            )
            .await
            .expect("O2 replay");
        assert_eq!(world.executions.load(Ordering::SeqCst), 0, "O2/E4");

        let commits_before = world.commits.lock().unwrap().len();
        let conflict = controller
            .prepare(
                Id("other-outcome".into()),
                definition.clone(),
                pinned.clone(),
            )
            .await
            .expect_err("O3 active Outcome is retryable Busy");
        assert!(matches!(conflict, Error::Busy { .. }), "O3/E3");
        assert_eq!(world.commits.lock().unwrap().len(), commits_before, "O3/E3");
        assert_eq!(world.executions.load(Ordering::SeqCst), 0, "O3/E5");

        let active_definition_conflict = controller
            .prepare(
                stable.clone(),
                Definition::new("different", "FINAL", 2).unwrap(),
                pinned.clone(),
            )
            .await
            .expect_err("O4 active definition conflict");
        assert!(
            matches!(
                active_definition_conflict,
                Error::ActiveDefinitionConflict { .. }
            ),
            "O4/E4"
        );
        assert_eq!(world.commits.lock().unwrap().len(), commits_before, "O4/E4");

        controller
            .resume_active()
            .await
            .expect("O5 drive")
            .expect("O5 terminal report");
        let terminal_commits = world.commits.lock().unwrap().len();
        let terminal_executions = world.executions.load(Ordering::SeqCst);
        controller
            .prepare(
                stable.clone(),
                definition.clone(),
                binding_named("worker-v3", "grader-v3"),
            )
            .await
            .expect("O5 exact terminal replay");
        assert_eq!(
            world.commits.lock().unwrap().len(),
            terminal_commits,
            "O5/E5"
        );
        assert_eq!(
            world.executions.load(Ordering::SeqCst),
            terminal_executions,
            "O5/E5"
        );
        let terminal_conflict = controller
            .prepare(
                stable,
                Definition::new("different", "FINAL", 2).unwrap(),
                pinned,
            )
            .await
            .expect_err("O6 terminal payload conflict");
        assert!(
            matches!(terminal_conflict, Error::ActiveDefinitionConflict { .. }),
            "O6/E4"
        );
        assert_eq!(
            world.commits.lock().unwrap().len(),
            terminal_commits,
            "O6/E4"
        );
    }

    #[tokio::test]
    async fn prepare_is_fenced_across_active_active_replicas() {
        // Cause/effect graph: C1 two controllers prepare one stable command
        // from the same empty Thread prefix; C2 they instead prepare different
        // outcome ids. Effects: E1 C1 yields two idempotent successes and one
        // durable create; E2 C2 yields one success plus retryable Busy and one
        // durable create; E3 no Worker/Grader Run executes during either rule.
        // Decision table: F1=C1=>E1+E3; F2=C2=>E2+E3.
        // Constraints/invariants: the Thread commit fence admits one create;
        // identical competitors converge while different ids cannot both win.
        let same_world = World::new(&[]);
        let same_thread = ThreadId("active-active-same".into());
        let grader = RangeGrader;
        let left = Controller::new(
            &same_thread,
            &same_world,
            &same_world,
            &same_world,
            &same_world,
            RuntimeRunContext::new(),
            &grader,
        );
        let right = Controller::new(
            &same_thread,
            &same_world,
            &same_world,
            &same_world,
            &same_world,
            RuntimeRunContext::new(),
            &grader,
        );
        let definition = Definition::new("ship", "FINAL", 2).unwrap();
        let (left_result, right_result) = tokio::join!(
            left.prepare(Id("same".into()), definition.clone(), binding()),
            right.prepare(Id("same".into()), definition.clone(), binding()),
        );
        assert!(left_result.is_ok() && right_result.is_ok(), "F1/E1");
        assert_eq!(same_world.commits.lock().unwrap().len(), 1, "F1/E1");
        assert_eq!(same_world.executions.load(Ordering::SeqCst), 0, "F1/E3");

        let competing_world = World::new(&[]);
        let competing_thread = ThreadId("active-active-competing".into());
        let left = Controller::new(
            &competing_thread,
            &competing_world,
            &competing_world,
            &competing_world,
            &competing_world,
            RuntimeRunContext::new(),
            &grader,
        );
        let right = Controller::new(
            &competing_thread,
            &competing_world,
            &competing_world,
            &competing_world,
            &competing_world,
            RuntimeRunContext::new(),
            &grader,
        );
        let (left_result, right_result) = tokio::join!(
            left.prepare(Id("left".into()), definition.clone(), binding()),
            right.prepare(Id("right".into()), definition, binding()),
        );
        assert_eq!(
            usize::from(left_result.is_ok()) + usize::from(right_result.is_ok()),
            1,
            "F2/E2"
        );
        let loser = if left_result.is_ok() {
            right_result
        } else {
            left_result
        };
        assert!(matches!(loser, Err(Error::Busy { .. })), "F2/E2");
        assert_eq!(competing_world.commits.lock().unwrap().len(), 1, "F2/E2");
        assert_eq!(
            competing_world.executions.load(Ordering::SeqCst),
            0,
            "F2/E3"
        );
    }

    #[tokio::test]
    async fn restart_after_worker_commit_reuses_the_stable_run() {
        // Test design — Causes: a stable Worker Run is already committed before
        // a fresh controller resumes the Outcome. Effects: grading observes that
        // Run and completes without another execution. Constraints/invariants:
        // committed Run identity is the sole replay authority. Decision rule R1:
        // committed worker+restart=>execution count remains one.
        let world = World::new(&["FINAL"]);
        let thread = ThreadId("worker-thread".into());
        let definition = Definition::new("ship", "FINAL", 2).unwrap();
        let binding = binding();
        let outcome_id = Id("outcome-1".into());
        let mut state = State::new(outcome_id.clone(), 0);
        let persistence = ThreadOutcomeState::new(&thread, &world, &world);
        persistence
            .create(&definition, &binding, &state)
            .await
            .unwrap();
        state.start(worker_run_id(&outcome_id, 0)).unwrap();
        persistence
            .commit_if_current(0, &state, None)
            .await
            .unwrap();

        world
            .execute(
                RunActivation::new(
                    worker_run_id(&outcome_id, 0),
                    thread.clone(),
                    binding.worker.clone(),
                    vec![Message::text(
                        MessageId(worker_input_id(&outcome_id, 0)),
                        Role::User,
                        "work",
                    )],
                ),
                RuntimeRunContext::new(),
            )
            .await
            .unwrap();
        assert_eq!(world.executions.load(Ordering::SeqCst), 1);

        let grader = RangeGrader;
        let report = Controller::new(
            &thread,
            &world,
            &world,
            &world,
            &world,
            RuntimeRunContext::new(),
            &grader,
        )
        .define_or_resume(outcome_id, definition, binding)
        .await
        .unwrap();
        assert_eq!(report.iterations[0].result, EvaluationResult::Satisfied);
        assert_eq!(
            world.executions.load(Ordering::SeqCst),
            1,
            "the committed Worker Run must be observed, not inferred twice"
        );
    }

    #[tokio::test]
    async fn acknowledgment_loss_and_command_retries_reuse_one_stable_run() {
        // Cause/effect graph: C1 the final needs-revision Grade durably enters
        // Acknowledging; C2 its stable acknowledgment Run commits, but the
        // executor response is lost before the Outcome head advances; C3 a
        // replacement resumes from committed Thread truth; C4 the original
        // Outcome definition is retried exactly after completion; C5 the same
        // Outcome id is retried with a changed definition; C6 continuation is
        // delivered again after completion. Effects: E1 C2 returns an
        // infrastructure error while retaining Acknowledging plus the terminal
        // Run; E2 C3 completes without a second acknowledgment execution or
        // transcript pair; E3 C4 returns the original preparation coordinate
        // without a commit; E4 C5 conflicts without a commit; E5 C6 observes no
        // active aggregate and performs no work. Constraints: identity derives
        // only from Outcome id/role/iteration, the committed Run is the retry
        // oracle, and a newly resolved binding is not a command-replay axis
        // because the aggregate retains its originally pinned binding.
        //
        // | Rule | Durable Run | Retry                     | Effect       |
        // | R1   | ack committed | response lost          | E1           |
        // | R2   | ack committed | replacement resume     | E2           |
        // | R3   | completed     | exact definition       | E3           |
        // | R4   | completed     | changed definition     | E4           |
        // | R5   | completed     | duplicate continuation | E5           |
        let outcome_id = Id("ack-loss-outcome".into());
        let acknowledgment = acknowledgment_run_id(&outcome_id);
        let world = World::new(&["draft", "acknowledged"])
            .with_lost_response_after_commit(acknowledgment.clone());
        let thread = ThreadId("ack-loss-worker".into());
        let definition = Definition::new("ship", "FINAL", 1).unwrap();
        let binding = binding();
        let grader = RangeGrader;
        let controller = Controller::new(
            &thread,
            &world,
            &world,
            &world,
            &world,
            RuntimeRunContext::new(),
            &grader,
        );
        let preparation_cursor = controller
            .prepare(outcome_id.clone(), definition.clone(), binding.clone())
            .await
            .expect("R1 prepare");

        assert!(
            matches!(
                controller.resume_active().await,
                Err(Error::Execution(ExecutionFailure::WorkerFailed(ref message)))
                    if message.contains("simulated response loss")
            ),
            "R1/E1"
        );
        let after_loss = ThreadOutcomeState::new(&thread, &world, &world)
            .active()
            .await
            .unwrap()
            .expect("R1/E1 aggregate remains active");
        assert_eq!(
            after_loss.state.phase,
            Phase::Acknowledging {
                run_id: acknowledgment.clone()
            },
            "R1/E1"
        );
        assert_eq!(
            world.run_state(&acknowledgment),
            Some(RunState::Ended(EndCause::NaturalEnd)),
            "R1/E1 committed acknowledgment Run is retry truth"
        );
        assert_eq!(world.executions.load(Ordering::SeqCst), 2, "R1/E1");

        let replacement = Controller::new(
            &thread,
            &world,
            &world,
            &world,
            &world,
            RuntimeRunContext::new(),
            &grader,
        );
        let report = replacement
            .resume_active()
            .await
            .expect("R2 replacement")
            .expect("R2 completed report");
        assert_eq!(
            report.iterations[0].result,
            EvaluationResult::MaxIterationsReached,
            "R2/E2"
        );
        assert!(
            report.iterations[0]
                .messages
                .iter()
                .any(|message| message.text_content() == "acknowledged"),
            "R2/E2"
        );
        assert_eq!(world.executions.load(Ordering::SeqCst), 2, "R2/E2");
        assert_eq!(
            world
                .commits
                .lock()
                .unwrap()
                .iter()
                .filter(|commit| commit.run_id() == &acknowledgment)
                .count(),
            1,
            "R2/E2 exactly one acknowledgment Run commit"
        );
        let transcript = world.committed_messages(&thread);
        for message_id in [
            format!("outcome/{}/ack/input", outcome_id.0),
            format!("{}/reply", acknowledgment.0),
        ] {
            assert_eq!(
                transcript
                    .iter()
                    .filter(|message| message.id.0 == message_id)
                    .count(),
                1,
                "R2/E2 exactly one acknowledgment transcript row for {message_id}"
            );
        }

        let commits_after_completion = world.commits.lock().unwrap().len();
        assert_eq!(
            replacement
                .prepare(
                    outcome_id.clone(),
                    definition.clone(),
                    binding_named("current-worker", "current-grader"),
                )
                .await
                .expect("R3 exact replay"),
            preparation_cursor,
            "R3/E3"
        );
        assert_eq!(
            world.commits.lock().unwrap().len(),
            commits_after_completion,
            "R3/E3"
        );
        assert!(
            matches!(
                replacement
                    .prepare(
                        outcome_id,
                        Definition::new("changed", "FINAL", 1).unwrap(),
                        binding,
                    )
                    .await,
                Err(Error::ActiveDefinitionConflict { .. })
            ),
            "R4/E4"
        );
        assert_eq!(
            world.commits.lock().unwrap().len(),
            commits_after_completion,
            "R4/E4"
        );
        assert!(
            replacement.resume_active().await.unwrap().is_none(),
            "R5/E5"
        );
        assert_eq!(world.executions.load(Ordering::SeqCst), 2, "R5/E5");
    }

    #[tokio::test]
    async fn grader_materializes_only_the_current_worker_range_from_a_frozen_snapshot() {
        // Test design — Causes: unrelated old Thread history precedes the current
        // Worker's committed output. Effects: the Grader receives the frozen
        // snapshot coordinate and only the current Run range. Constraints/
        // invariants: no earlier transcript row leaks into grading. Decision rule
        // G1: old prefix+current range=>exact range 2..3 and text FINAL only.
        let world = World::new(&["FINAL"]);
        let thread = ThreadId("window-worker".into());
        world
            .commit(ThreadCommit::assemble(
                thread.clone(),
                awaken_agent_contract::thread::commit::staged::RunDisposition::ended(
                    RunId("old-run".into()),
                    EndCause::NaturalEnd,
                ),
                false,
                vec![Message::text(
                    MessageId("old".into()),
                    Role::User,
                    "unrelated old history",
                )],
                Vec::new(),
                Vec::new(),
            ))
            .await
            .unwrap();
        let grader = RecordingWindowGrader {
            seen: Mutex::new(Vec::new()),
        };
        Controller::new(
            &thread,
            &world,
            &world,
            &world,
            &world,
            RuntimeRunContext::new(),
            &grader,
        )
        .define_or_resume(
            Id("window-outcome".into()),
            Definition::new("ship", "FINAL", 2).unwrap(),
            binding(),
        )
        .await
        .unwrap();

        let seen = grader.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].transcript_snapshot.end_seq, 3);
        assert_eq!(seen[0].transcript_ranges, vec![TranscriptRange::new(2, 3)]);
        assert_eq!(
            seen[0]
                .transcript
                .iter()
                .map(Message::text_content)
                .collect::<Vec<_>>(),
            ["FINAL"]
        );
    }

    #[tokio::test]
    async fn recovery_grades_with_the_persisted_snapshot_not_current_configuration() {
        // Test design — Causes: recovery supplies current v2 bindings while the
        // durable Outcome froze v1. Effects: execution succeeds and Grader v1 is
        // used. Constraints/invariants: persisted snapshot authority outranks
        // mutable configuration during recovery. Decision rule S1:
        // persisted-v1+current-v2=>observe grader-v1 exactly once.
        let world = World::new(&["deliverable"]);
        let thread = ThreadId("worker-thread".into());
        let definition = Definition::new("ship", "rubric", 2).unwrap();
        let persisted = binding_named("worker-v1", "grader-v1");
        ThreadOutcomeState::new(&thread, &world, &world)
            .create(
                &definition,
                &persisted,
                &State::new(Id("outcome-1".into()), 0),
            )
            .await
            .unwrap();
        let grader = SnapshotGrader {
            seen: Mutex::new(Vec::new()),
        };

        let report = Controller::new(
            &thread,
            &world,
            &world,
            &world,
            &world,
            RuntimeRunContext::new(),
            &grader,
        )
        .define_or_resume(
            // Recovery reuses the stable Event-owned Outcome id while the
            // persisted aggregate, not current configuration, owns its binding.
            Id("outcome-1".into()),
            definition,
            binding_named("worker-v2", "grader-v2"),
        )
        .await
        .unwrap();

        assert_eq!(report.iterations[0].result, EvaluationResult::Satisfied);
        assert_eq!(&*grader.seen.lock().unwrap(), &["grader-v1"]);
    }
}
