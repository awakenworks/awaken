---------------------- MODULE LocalInstanceRecovery ----------------------
EXTENDS Naturals

(* Bounded model of single-host AllInOne + SQLite physical attempt recovery:
   - At most one live OS process holds the kernel ExclusiveFileLock on data_dir.
   - Each started OS process mints a strictly fresh 24-hex process prefix
     (1..MaxProcess) and stamps every co-located Worker incarnation as
     <24-hex prefix><8-hex monotonic seq>, requiring zero sidecar files.
   - An in-process Worker restart inside the same live OS process closes/replaces
     the prior incarnation in Registry while sharing the live process prefix,
     and must NEVER trigger a false WorkerProcessExit or slot retirement.
   - WorkerProcessExit requires BOTH closed Registry incarnation AND a strictly
     different live OS process prefix proving the prior lock holder died.
   - Retiring the physical attempt slot additionally requires execution-domain
     closure: ModelOnly retires after worker death alone; LocalSandbox requires
     observed PID-namespace quiescence on the exact bound realization inode
     (recorded strictly before execve via bwrap --block-fd pre-GO gating;
     neither Live nor ReplacedInode ABA); Opaque never retires automatically.
   - A crashing successor (P2 crashing before P1's sandbox exits, followed by P3)
     never loses safety or falsely retires an active sandbox. *)

CONSTANTS MaxProcess

Processes == 1..MaxProcess
Domains == {"ModelOnly", "LocalSandbox", "Opaque"}
SandboxStates == {"Idle", "Live", "Quiescent", "ReplacedInode"}
SlotStates == {"Idle", "Active", "Closing", "Retired"}

VARIABLES
    lockHolder,          \* 0 = unlocked, or p \in Processes
    processAlive,        \* [Processes -> BOOLEAN]
    processUsed,         \* [Processes -> BOOLEAN] (fresh 24-hex prefix per OS process)
    evidenceOwner,       \* 0 = none, or p \in Processes (prefix encoded in incarnation_id)
    inProcessRestarted,  \* BOOLEAN (same OS process restarted its co-located Worker)
    workerClosed,        \* BOOLEAN (Dead or Quiesced in Registry)
    processExitObserved, \* BOOLEAN (WorkerProcessExit persisted)
    domainKind,          \* Domains
    sandboxState,        \* SandboxStates
    slotState,           \* SlotStates
    successorAdmitted    \* BOOLEAN

vars == <<lockHolder, processAlive, processUsed, evidenceOwner, inProcessRestarted,
          workerClosed, processExitObserved, domainKind, sandboxState, slotState,
          successorAdmitted>>

TypeOK ==
    /\ lockHolder \in ({0} \cup Processes)
    /\ processAlive \in [Processes -> BOOLEAN]
    /\ processUsed \in [Processes -> BOOLEAN]
    /\ evidenceOwner \in ({0} \cup Processes)
    /\ inProcessRestarted \in BOOLEAN
    /\ workerClosed \in BOOLEAN
    /\ processExitObserved \in BOOLEAN
    /\ domainKind \in Domains
    /\ sandboxState \in SandboxStates
    /\ slotState \in SlotStates
    /\ successorAdmitted \in BOOLEAN

Init ==
    /\ lockHolder = 0
    /\ processAlive = [p \in Processes |-> FALSE]
    /\ processUsed = [p \in Processes |-> FALSE]
    /\ evidenceOwner = 0
    /\ inProcessRestarted = FALSE
    /\ workerClosed = FALSE
    /\ processExitObserved = FALSE
    /\ domainKind = "ModelOnly"
    /\ sandboxState = "Idle"
    /\ slotState = "Idle"
    /\ successorAdmitted = FALSE

\* OS kernel ExclusiveFileLock permits at most one live holder on data_dir.
StartProcess(p) ==
    /\ lockHolder = 0
    /\ ~processUsed[p]
    /\ lockHolder' = p
    /\ processAlive' = [processAlive EXCEPT ![p] = TRUE]
    /\ processUsed' = [processUsed EXCEPT ![p] = TRUE]
    /\ UNCHANGED <<evidenceOwner, inProcessRestarted, workerClosed, processExitObserved,
                   domainKind, sandboxState, slotState, successorAdmitted>>

\* Live holder binds one physical attempt with <prefix p><seq> encoded directly
\* into the incarnation_id (and pre-GO records LocalSandbox participant before exec).
BeginAttempt(p, d) ==
    /\ lockHolder = p
    /\ processAlive[p]
    /\ slotState = "Idle"
    /\ evidenceOwner = 0
    /\ evidenceOwner' = p
    /\ domainKind' = d
    /\ sandboxState' = IF d = "ModelOnly" THEN "Idle" ELSE "Live"
    /\ slotState' = "Active"
    /\ UNCHANGED <<lockHolder, processAlive, processUsed, inProcessRestarted, workerClosed,
                   processExitObserved, successorAdmitted>>

\* In-process Worker supervisor restart inside the SAME live OS process p:
\* closes/replaces the prior incarnation in Registry while retaining prefix p.
InProcessWorkerRestart(p) ==
    /\ lockHolder = p
    /\ processAlive[p]
    /\ evidenceOwner = p
    /\ ~inProcessRestarted
    /\ inProcessRestarted' = TRUE
    /\ workerClosed' = TRUE
    /\ UNCHANGED <<lockHolder, processAlive, processUsed, evidenceOwner,
                   processExitObserved, domainKind, sandboxState, slotState,
                   successorAdmitted>>

\* Hard crash (SIGKILL): kernel releases ExclusiveFileLock immediately;
\* any child sandbox may still be Live until kernel/init finishes exiting.
CrashProcess(p) ==
    /\ lockHolder = p
    /\ processAlive[p]
    /\ lockHolder' = 0
    /\ processAlive' = [processAlive EXCEPT ![p] = FALSE]
    /\ UNCHANGED <<processUsed, evidenceOwner, inProcessRestarted, workerClosed,
                   processExitObserved, domainKind, sandboxState, slotState,
                   successorAdmitted>>

\* Bounded sandbox PID-namespace init exits (or host reboots).
SandboxExit ==
    /\ sandboxState = "Live"
    /\ evidenceOwner # 0
    /\ ~processAlive[evidenceOwner]
    /\ sandboxState' = "Quiescent"
    /\ UNCHANGED <<lockHolder, processAlive, processUsed, evidenceOwner,
                   inProcessRestarted, workerClosed, processExitObserved, domainKind,
                   slotState, successorAdmitted>>

\* Adversarial filesystem ABA: sandbox root directory inode/incarnation replaced.
SandboxAbaReplace ==
    /\ sandboxState \in {"Live", "Quiescent"}
    /\ slotState \in {"Active", "Closing"}
    /\ sandboxState' = "ReplacedInode"
    /\ UNCHANGED <<lockHolder, processAlive, processUsed, evidenceOwner,
                   inProcessRestarted, workerClosed, processExitObserved, domainKind,
                   slotState, successorAdmitted>>

\* Registry closes the expired or superseded worker incarnation to Dead/Quiesced.
CloseWorkerInRegistry ==
    /\ evidenceOwner # 0
    /\ ~processAlive[evidenceOwner]
    /\ ~workerClosed
    /\ workerClosed' = TRUE
    /\ UNCHANGED <<lockHolder, processAlive, processUsed, evidenceOwner,
                   inProcessRestarted, processExitObserved, domainKind, sandboxState,
                   slotState, successorAdmitted>>

\* LocalProcessEvidence proves prior process exit only when holding the lock
\* under a strictly different OS process prefix (p # evidenceOwner) and Registry closed.
ObserveWorkerExit(p) ==
    /\ lockHolder = p
    /\ processAlive[p]
    /\ slotState = "Active"
    /\ workerClosed
    /\ evidenceOwner # 0
    /\ evidenceOwner # p
    /\ processExitObserved' = TRUE
    /\ slotState' = "Closing"
    /\ UNCHANGED <<lockHolder, processAlive, processUsed, evidenceOwner,
                   inProcessRestarted, workerClosed, domainKind, sandboxState,
                   successorAdmitted>>

\* Close attempt execution domains: ModelOnly retires on worker exit alone;
\* LocalSandbox requires observed Quiescent on the exact bound inode;
\* Opaque and ReplacedInode never retire.
RetireSlot(p) ==
    /\ lockHolder = p
    /\ processAlive[p]
    /\ slotState = "Closing"
    /\ processExitObserved
    /\ (domainKind = "ModelOnly"
        \/ (domainKind = "LocalSandbox" /\ sandboxState = "Quiescent"))
    /\ slotState' = "Retired"
    /\ UNCHANGED <<lockHolder, processAlive, processUsed, evidenceOwner,
                   inProcessRestarted, workerClosed, processExitObserved, domainKind,
                   sandboxState, successorAdmitted>>

\* Successor physical admission requires the original physical slot to be Retired.
AdmitSuccessor(p) ==
    /\ lockHolder = p
    /\ processAlive[p]
    /\ slotState = "Retired"
    /\ ~successorAdmitted
    /\ successorAdmitted' = TRUE
    /\ UNCHANGED <<lockHolder, processAlive, processUsed, evidenceOwner,
                   inProcessRestarted, workerClosed, processExitObserved, domainKind,
                   sandboxState, slotState>>

Next ==
    \/ \E p \in Processes : StartProcess(p)
    \/ \E p \in Processes, d \in Domains : BeginAttempt(p, d)
    \/ \E p \in Processes : InProcessWorkerRestart(p)
    \/ \E p \in Processes : CrashProcess(p)
    \/ SandboxExit
    \/ SandboxAbaReplace
    \/ CloseWorkerInRegistry
    \/ \E p \in Processes : ObserveWorkerExit(p)
    \/ \E p \in Processes : RetireSlot(p)
    \/ \E p \in Processes : AdmitSuccessor(p)

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----

SingleLiveHolder ==
    /\ \A p1, p2 \in Processes :
        (processAlive[p1] /\ processAlive[p2]) => p1 = p2
    /\ \A p \in Processes : processAlive[p] <=> (lockHolder = p)

ExitRequiresDeadClosedOwner ==
    processExitObserved =>
        (evidenceOwner # 0 /\ ~processAlive[evidenceOwner] /\ workerClosed)

NoRetireWhileOwnerAlive ==
    (slotState = "Retired") =>
        (evidenceOwner # 0 /\ ~processAlive[evidenceOwner] /\ processExitObserved)

NoRetireWhileSandboxActiveOrAba ==
    (slotState = "Retired") =>
        /\ domainKind # "Opaque"
        /\ (domainKind = "LocalSandbox" => sandboxState = "Quiescent")
        /\ sandboxState # "ReplacedInode"

NoConcurrentPhysicalExecution ==
    successorAdmitted =>
        /\ slotState = "Retired"
        /\ evidenceOwner # 0
        /\ ~processAlive[evidenceOwner]
        /\ (domainKind = "ModelOnly" \/ sandboxState = "Quiescent")

\* Shared provider-agnostic termination evidence refinement contract.
\* Local single-host ExclusiveFileLock + PID-namespace observation retains its
\* own single-host TCB while proving the exact same contract laws as cloud K8s.
EvidenceContract == INSTANCE PhysicalTerminationEvidence WITH
    Subjects         <- Processes,
    eBound           <- IF evidenceOwner = 0 THEN {} ELSE {evidenceOwner},
    eSubjectAlive    <- processAlive,
    eAdmissionClosed <- IF evidenceOwner # 0 /\ workerClosed THEN {evidenceOwner} ELSE {},
    eExitProven      <- IF evidenceOwner # 0 /\ processExitObserved THEN {evidenceOwner} ELSE {},
    eDomainActive    <- [p \in Processes |->
                            p = evidenceOwner /\
                            (domainKind = "Opaque"
                             \/ (domainKind = "LocalSandbox" /\ sandboxState # "Quiescent"))],
    eDomainClosed    <- IF evidenceOwner # 0 /\ slotState = "Retired" THEN {evidenceOwner} ELSE {}

Safety ==
    /\ TypeOK
    /\ SingleLiveHolder
    /\ ExitRequiresDeadClosedOwner
    /\ NoRetireWhileOwnerAlive
    /\ NoRetireWhileSandboxActiveOrAba
    /\ NoConcurrentPhysicalExecution
    /\ EvidenceContract!Safety

=============================================================================
