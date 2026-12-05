-------------------- MODULE PhysicalTerminationEvidence --------------------
(* Provider-agnostic refinement contract for physical Worker and execution-domain
   termination evidence.

   Every physical evidence provider — cloud Kubernetes Pod observation
   (`K8sProcessObservation.tla`), local single-host ExclusiveFileLock +
   PID-namespace observation (`LocalInstanceRecovery.tla`), or any future
   provider (systemd user units, Windows Job Objects, microVMs) — models its
   own fault domain and TCB assumptions independently, and proves via
   `INSTANCE PhysicalTerminationEvidence WITH ...` that every emitted worker
   exit receipt and domain closure satisfies these shared safety laws without
   cross-contaminating fault domains. *)

CONSTANTS Subjects

VARIABLES
    eBound,           \* SUBSET Subjects: physically bound subjects
    eSubjectAlive,    \* [Subjects -> BOOLEAN]: ground-truth OS/container liveness
    eAdmissionClosed, \* SUBSET Subjects: Registry admission closed (Dead/Quiesced)
    eExitProven,      \* SUBSET Subjects: provider emitted durable WorkerProcessExit
    eDomainActive,    \* [Subjects -> BOOLEAN]: ground-truth execution domain liveness
    eDomainClosed     \* SUBSET Subjects: provider proved execution domain quiescent

eVars == <<eBound, eSubjectAlive, eAdmissionClosed, eExitProven, eDomainActive, eDomainClosed>>

TypeOK ==
    /\ eBound \subseteq Subjects
    /\ eSubjectAlive \in [Subjects -> BOOLEAN]
    /\ eAdmissionClosed \subseteq Subjects
    /\ eExitProven \subseteq Subjects
    /\ eDomainActive \in [Subjects -> BOOLEAN]
    /\ eDomainClosed \subseteq Subjects

\* Law 1: A durable WorkerProcessExit receipt can only be emitted for a
\* physically bound, Registry-closed subject that is genuinely no longer alive.
ExitProvenRequiresBoundClosedDead ==
    \A s \in eExitProven :
        /\ s \in eBound
        /\ s \in eAdmissionClosed
        /\ ~eSubjectAlive[s]

\* Law 2: Execution-domain closure can only be emitted for a subject whose
\* worker exit is proven AND whose controlled execution domain is genuinely idle.
DomainClosedRequiresExitAndQuiescence ==
    \A s \in eDomainClosed :
        /\ s \in eExitProven
        /\ ~eDomainActive[s]

Safety ==
    /\ TypeOK
    /\ ExitProvenRequiresBoundClosedDead
    /\ DomainClosedRequiresExitAndQuiescence

=============================================================================
