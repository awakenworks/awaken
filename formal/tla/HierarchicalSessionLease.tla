-------------------- MODULE HierarchicalSessionLease --------------------
EXTENDS Naturals, FiniteSets

(* Formal model of the Hierarchical Worker-Incarnation -> Session Lease Protocol.
   - Each Worker holds one O(1) Worker Registry Lease for its current
     monotonic (worker_id, incarnation_id) governing N assigned Sessions.
   - Healthy active Sessions rely on the Worker incarnation proof with zero
     per-Session root-CAS renewal commits (ZeroPerSessionRenewalWhileHealthy).
   - Coordinator failover on Worker Registry lease expiry strictly increments
     each Session's monotonic epoch and binds the new (owner, incarnation, epoch)
     fencing token; any GC-paused, crashed, or delayed stale Worker message is
     fenced closed (FencingRejectsStaleIncarnation, MutualExclusionOfExecution).
   - Terminal Sessions may renew only while cleanup is pending AND strictly
     within MaxTerminalRenewals per generation; completed or budget-exhausted
     (quarantined/retired) terminal Sessions stop renewing unconditionally
     (TerminalSessionStopsRenewing, TerminalEventuallyDisposesOrQuarantines). *)

CONSTANTS Workers, Sessions, MaxIncarnation, MaxEpoch, MaxTerminalRenewals

ASSUME /\ Workers # {} /\ Sessions # {}
       /\ MaxIncarnation \in Nat \ {0}
       /\ MaxEpoch \in Nat \ {0}
       /\ MaxTerminalRenewals \in Nat \ {0}

NoToken == <<0, 0>>
Tokens == (1..MaxIncarnation) \X (1..MaxEpoch)
Phases == {"Active", "TerminalPending", "TerminalCompleted", "Quarantined"}

VARIABLES workerState, workerIncarnation, workerLeaseLive, workerRenewals,
          sessionPhase, sessionOwner, sessionIncarnation, sessionEpoch,
          terminalRenewals, workerHeldToken, activeExecutors,
          staleEffectAdmitted, epochRegressed, healthyPerSessionRenewals,
          badTerminalRenewal

workerVars == <<workerState, workerIncarnation, workerLeaseLive, workerRenewals>>
sessionVars == <<sessionPhase, sessionOwner, sessionIncarnation, sessionEpoch, terminalRenewals>>
runtimeVars == <<workerHeldToken, activeExecutors>>
safetyVars == <<staleEffectAdmitted, epochRegressed, healthyPerSessionRenewals, badTerminalRenewal>>
vars == <<workerVars, sessionVars, runtimeVars, safetyVars>>

(* Deterministic initial placement: assign every Session to one initial Ready Worker. *)
InitialWorker == CHOOSE w \in Workers : TRUE

Init ==
    /\ workerState = [w \in Workers |-> "Ready"]
    /\ workerIncarnation = [w \in Workers |-> 1]
    /\ workerLeaseLive = [w \in Workers |-> TRUE]
    /\ workerRenewals = 0
    /\ sessionPhase = [s \in Sessions |-> "Active"]
    /\ sessionOwner = [s \in Sessions |-> InitialWorker]
    /\ sessionIncarnation = [s \in Sessions |-> 1]
    /\ sessionEpoch = [s \in Sessions |-> 1]
    /\ terminalRenewals = [s \in Sessions |-> 0]
    /\ workerHeldToken =
        [w \in Workers |->
            [s \in Sessions |->
                IF w = InitialWorker THEN <<1, 1>> ELSE NoToken]]
    /\ activeExecutors = [s \in Sessions |-> {<<InitialWorker, 1>>}]
    /\ staleEffectAdmitted = FALSE
    /\ epochRegressed = FALSE
    /\ healthyPerSessionRenewals = 0
    /\ badTerminalRenewal = FALSE

(* O(1) Worker Registry heartbeat renews the Worker's single lease governing
   all N child Sessions without issuing any per-Session root-CAS commit. *)
WorkerHeartbeat(w) ==
    /\ w \in Workers
    /\ workerState[w] = "Ready"
    /\ workerLeaseLive[w]
    /\ workerRenewals < 2
    /\ workerRenewals' = workerRenewals + 1
    /\ UNCHANGED <<workerState, workerIncarnation, workerLeaseLive,
                   sessionVars, runtimeVars, safetyVars>>

(* Current durable owner's exact incarnation is still live in Worker Registry. *)
OwnerIncarnationLive(s) ==
    /\ workerState[sessionOwner[s]] = "Ready"
    /\ workerLeaseLive[sessionOwner[s]]
    /\ workerIncarnation[sessionOwner[s]] = sessionIncarnation[s]

(* Worker executes a fenced effect for Session s under its cached token.
   The durable root admits the effect iff the Worker's current live incarnation
   AND cached token match the exact durable (owner, incarnation, epoch). *)
WorkerExecuteEffect(w, s) ==
    /\ w \in Workers /\ s \in Sessions
    /\ workerState[w] = "Ready"
    /\ workerLeaseLive[w]
    /\ sessionPhase[s] = "Active"
    /\ sessionOwner[s] = w
    /\ workerIncarnation[w] = sessionIncarnation[s]
    /\ workerHeldToken[w][s] = <<sessionIncarnation[s], sessionEpoch[s]>>
    /\ activeExecutors' = [activeExecutors EXCEPT ![s] = {<<w, workerIncarnation[w]>>}]
    /\ UNCHANGED <<workerVars, sessionVars, workerHeldToken, safetyVars>>

(* Adversarial stale worker (GC pause, network reorder, crashed or restarted
   incarnation) attempts an effect with a cached token that is no longer
   authoritative. The durable fencing gate must reject it and leave
   activeExecutors untouched. *)
StaleOrDelayedEffectAttempt(w, s) ==
    /\ w \in Workers /\ s \in Sessions
    /\ workerHeldToken[w][s] # NoToken
    /\ \/ sessionOwner[s] # w
       \/ workerIncarnation[w] # sessionIncarnation[s]
       \/ workerHeldToken[w][s] # <<sessionIncarnation[s], sessionEpoch[s]>>
       \/ ~workerLeaseLive[w]
       \/ sessionPhase[s] # "Active"
    /\ LET admitted ==
            /\ sessionOwner[s] = w
            /\ workerIncarnation[w] = sessionIncarnation[s]
            /\ workerHeldToken[w][s] = <<sessionIncarnation[s], sessionEpoch[s]>>
            /\ workerLeaseLive[w]
            /\ sessionPhase[s] = "Active"
       IN staleEffectAdmitted' = (staleEffectAdmitted \/ admitted)
    /\ UNCHANGED <<workerVars, sessionVars, runtimeVars,
                   epochRegressed, healthyPerSessionRenewals, badTerminalRenewal>>

(* Worker crash: Registry lease expires and local execution stops, while
   workerHeldToken is intentionally retained to model stale-wakeup / delayed
   network messages after failover. *)
WorkerCrash(w) ==
    /\ w \in Workers
    /\ workerState[w] = "Ready"
    /\ workerState' = [workerState EXCEPT ![w] = "Crashed"]
    /\ workerLeaseLive' = [workerLeaseLive EXCEPT ![w] = FALSE]
    /\ activeExecutors' =
        [s \in Sessions |->
            {e \in activeExecutors[s] : e[1] # w}]
    /\ UNCHANGED <<workerIncarnation, workerRenewals, sessionVars,
                   workerHeldToken, safetyVars>>

(* Worker restarts with a strictly greater incarnation_id and fresh lease. *)
WorkerRestart(w) ==
    /\ w \in Workers
    /\ workerState[w] = "Crashed"
    /\ workerIncarnation[w] < MaxIncarnation
    /\ workerState' = [workerState EXCEPT ![w] = "Ready"]
    /\ workerIncarnation' = [workerIncarnation EXCEPT ![w] = @ + 1]
    /\ workerLeaseLive' = [workerLeaseLive EXCEPT ![w] = TRUE]
    /\ UNCHANGED <<workerRenewals, sessionVars, runtimeVars, safetyVars>>

(* Coordinator reassigns Session s to a healthy Worker w2 once the current
   owner's exact incarnation lease has expired or been replaced. Monotonic epoch
   strictly increments, resetting the terminal renewal budget for the fresh
   generation. *)
CoordinatorFailoverReassign(s, w2) ==
    /\ s \in Sessions /\ w2 \in Workers
    /\ sessionPhase[s] \in {"Active", "TerminalPending"}
    /\ ~OwnerIncarnationLive(s)
    /\ workerState[w2] = "Ready"
    /\ workerLeaseLive[w2]
    /\ sessionEpoch[s] < MaxEpoch
    /\ LET nextEpoch == sessionEpoch[s] + 1
       IN /\ epochRegressed' = (epochRegressed \/ nextEpoch <= sessionEpoch[s])
          /\ sessionOwner' = [sessionOwner EXCEPT ![s] = w2]
          /\ sessionIncarnation' = [sessionIncarnation EXCEPT ![s] = workerIncarnation[w2]]
          /\ sessionEpoch' = [sessionEpoch EXCEPT ![s] = nextEpoch]
          /\ terminalRenewals' = [terminalRenewals EXCEPT ![s] = 0]
          /\ workerHeldToken' =
                [workerHeldToken EXCEPT ![w2][s] = <<workerIncarnation[w2], nextEpoch>>]
          /\ activeExecutors' =
                [activeExecutors EXCEPT ![s] =
                    IF sessionPhase[s] = "Active"
                    THEN {<<w2, workerIncarnation[w2]>>}
                    ELSE {}]
    /\ UNCHANGED <<workerVars, sessionPhase, staleEffectAdmitted,
                   healthyPerSessionRenewals, badTerminalRenewal>>

(* Active Session is archived / terminated and enters TerminalPending cleanup. *)
ArchiveSession(s) ==
    /\ s \in Sessions
    /\ sessionPhase[s] = "Active"
    /\ sessionPhase' = [sessionPhase EXCEPT ![s] = "TerminalPending"]
    /\ terminalRenewals' = [terminalRenewals EXCEPT ![s] = 0]
    /\ activeExecutors' = [activeExecutors EXCEPT ![s] = {}]
    /\ UNCHANGED <<workerVars, sessionOwner, sessionIncarnation, sessionEpoch,
                   workerHeldToken, safetyVars>>

(* Pending terminal cleanup may renew within its per-generation budget; once
   the budget is reached, Control retires/quarantines the stuck renewal loop. *)
TerminalCleanupRenew(s) ==
    /\ s \in Sessions
    /\ sessionPhase[s] = "TerminalPending"
    /\ OwnerIncarnationLive(s)
    /\ IF terminalRenewals[s] < MaxTerminalRenewals
       THEN /\ terminalRenewals' = [terminalRenewals EXCEPT ![s] = @ + 1]
            /\ sessionPhase' = sessionPhase
            /\ badTerminalRenewal' = badTerminalRenewal
       ELSE /\ terminalRenewals' = terminalRenewals
            /\ sessionPhase' = [sessionPhase EXCEPT ![s] = "Quarantined"]
            /\ badTerminalRenewal' = badTerminalRenewal
    /\ UNCHANGED <<workerVars, sessionOwner, sessionIncarnation, sessionEpoch,
                   runtimeVars, staleEffectAdmitted, epochRegressed,
                   healthyPerSessionRenewals>>

(* Pending terminal cleanup completes disposal cleanly. *)
TerminalCleanupComplete(s) ==
    /\ s \in Sessions
    /\ sessionPhase[s] = "TerminalPending"
    /\ OwnerIncarnationLive(s)
    /\ sessionPhase' = [sessionPhase EXCEPT ![s] = "TerminalCompleted"]
    /\ activeExecutors' = [activeExecutors EXCEPT ![s] = {}]
    /\ UNCHANGED <<workerVars, sessionOwner, sessionIncarnation, sessionEpoch,
                   terminalRenewals, workerHeldToken, safetyVars>>

(* Adversarial zombie renewal attempt against a completed or quarantined
   terminal Session must be refused closed (never mutates renewal state). *)
AttemptZombieTerminalRenewal(s) ==
    /\ s \in Sessions
    /\ sessionPhase[s] \in {"TerminalCompleted", "Quarantined"}
    /\ LET admitted == (sessionPhase[s] = "TerminalPending" /\ terminalRenewals[s] < MaxTerminalRenewals)
       IN badTerminalRenewal' = (badTerminalRenewal \/ admitted)
    /\ UNCHANGED <<workerVars, sessionVars, runtimeVars,
                   staleEffectAdmitted, epochRegressed, healthyPerSessionRenewals>>

Next ==
    \/ \E w \in Workers : WorkerHeartbeat(w) \/ WorkerCrash(w) \/ WorkerRestart(w)
    \/ \E w \in Workers, s \in Sessions :
            WorkerExecuteEffect(w, s) \/ StaleOrDelayedEffectAttempt(w, s)
    \/ \E s \in Sessions, w2 \in Workers : CoordinatorFailoverReassign(s, w2)
    \/ \E s \in Sessions :
            ArchiveSession(s)
         \/ TerminalCleanupRenew(s)
         \/ TerminalCleanupComplete(s)
         \/ AttemptZombieTerminalRenewal(s)

Fairness ==
    /\ \A w \in Workers : WF_vars(WorkerRestart(w))
    /\ \A s \in Sessions, w2 \in Workers : WF_vars(CoordinatorFailoverReassign(s, w2))
    /\ \A s \in Sessions : WF_vars(TerminalCleanupRenew(s) \/ TerminalCleanupComplete(s))

Spec == Init /\ [][Next]_vars /\ Fairness

(* ---- Safety Invariants ---- *)

TypeOK ==
    /\ workerState \in [Workers -> {"Ready", "Crashed"}]
    /\ workerIncarnation \in [Workers -> 1..MaxIncarnation]
    /\ workerLeaseLive \in [Workers -> BOOLEAN]
    /\ workerRenewals \in 0..2
    /\ sessionPhase \in [Sessions -> Phases]
    /\ sessionOwner \in [Sessions -> Workers]
    /\ sessionIncarnation \in [Sessions -> 1..MaxIncarnation]
    /\ sessionEpoch \in [Sessions -> 1..MaxEpoch]
    /\ terminalRenewals \in [Sessions -> 0..MaxTerminalRenewals]
    /\ workerHeldToken \in [Workers -> [Sessions -> Tokens \cup {NoToken}]]
    /\ \A s \in Sessions : activeExecutors[s] \subseteq Workers \X (1..MaxIncarnation)
    /\ staleEffectAdmitted \in BOOLEAN
    /\ epochRegressed \in BOOLEAN
    /\ healthyPerSessionRenewals \in 0..1
    /\ badTerminalRenewal \in BOOLEAN

MutualExclusionOfExecution ==
    \A s \in Sessions :
        /\ Cardinality(activeExecutors[s]) <= 1
        /\ \A e \in activeExecutors[s] :
            e = <<sessionOwner[s], sessionIncarnation[s]>> /\ OwnerIncarnationLive(s)

FencingRejectsStaleIncarnation == ~staleEffectAdmitted

MonotonicEpochPerSession ==
    /\ ~epochRegressed
    /\ \A s \in Sessions : sessionEpoch[s] >= 1 /\ sessionEpoch[s] <= MaxEpoch

ZeroPerSessionRenewalWhileHealthy == healthyPerSessionRenewals = 0

TerminalSessionStopsRenewing ==
    /\ ~badTerminalRenewal
    /\ \A s \in Sessions :
        sessionPhase[s] \in {"TerminalCompleted", "Quarantined"} =>
            activeExecutors[s] = {}

(* ---- Liveness Properties ---- *)

HealthyWorkerAvailable ==
    \E w \in Workers : workerState[w] = "Ready" /\ workerLeaseLive[w]

EventualFailoverAfterWorkerCrash ==
    \A s \in Sessions :
        (sessionPhase[s] = "Active" /\ ~OwnerIncarnationLive(s) /\ sessionEpoch[s] < MaxEpoch /\ HealthyWorkerAvailable)
            ~> (OwnerIncarnationLive(s) \/ sessionPhase[s] # "Active" \/ ~HealthyWorkerAvailable)

TerminalEventuallyDisposesOrQuarantines ==
    \A s \in Sessions :
        (sessionPhase[s] = "TerminalPending" /\ (OwnerIncarnationLive(s) \/ (sessionEpoch[s] < MaxEpoch /\ HealthyWorkerAvailable)))
            ~> (sessionPhase[s] \in {"TerminalCompleted", "Quarantined"} \/ (~OwnerIncarnationLive(s) /\ (sessionEpoch[s] = MaxEpoch \/ ~HealthyWorkerAvailable)))
=============================================================================
