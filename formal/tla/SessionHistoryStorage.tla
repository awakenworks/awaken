------------------------- MODULE SessionHistoryStorage -------------------------
EXTENDS Naturals, Sequences, FiniteSets

(* Bounded refinement of the PostgreSQL root/component transaction; the
   oracle is a ghost full history, never a second application writer.
   The existing activity kernel owns exact open and settlement. Thread
   observation and the external Sandbox release can occur separately.
   A database rollback stutters; during disposal a Worker may stop after
   the physical effect and later submit the same receipt. SQL and serde
   equivalence are tested separately against PostgreSQL. *)
CONSTANT MaxRevision

Threads == {1, 2}
Activities == {1, 2, 3}
ThreadOf(activity) == IF activity = 2 THEN 2 ELSE 1
Fields == {"epochs", "active", "sandbox", "config", "generation"}

VARIABLES epochs, active, settled, nextEpoch, run, sandbox, physical,
          config, generation, executionRef, oracle, facts, packedThrough, compact,
          observedRoot, usedPredecessor

Activity == INSTANCE SessionActivityKernel WITH
    ActivityIds <- Activities, MaxActivityEpoch <- MaxRevision,
    kActivityEpoch <- epochs, kActiveActivityEpochs <- active,
    kSettledActivities <- settled, kNextActivityEpoch <- nextEpoch

kv == <<epochs, active, settled, nextEpoch>>
sv == <<kv, sandbox, config, generation>>
hv == <<oracle, facts, packedThrough, compact>>
rv == <<observedRoot, usedPredecessor>>
vars == <<sv, run, physical, executionRef, hv, rv>>
View == [epochs |-> epochs, active |-> active, sandbox |-> sandbox,
         config |-> config, generation |-> generation]

Parts(r, old, state) ==
    { [key |-> k, revision |-> r, value |-> state[k]] :
        k \in {f \in Fields : r = 1 \/ old[f] # state[f]} }
At(r, k) ==
    LET v == {p \in facts : p.key = k /\ p.revision <= r}
    IN (CHOOSE p \in v : \A q \in v : q.revision <= p.revision).value

Init ==
    /\ Activity!Init
    /\ run = [t \in Threads |-> "Absent"]
    /\ sandbox = "Resident" /\ physical = TRUE /\ config = 1
    /\ generation = 1
    /\ executionRef = [a \in Activities |-> [epoch |-> 0, config |-> 0, generation |-> 0]]
    /\ oracle = <<View>> /\ facts = {}
    /\ packedThrough = 0 /\ compact = FALSE
    /\ observedRoot = [revision |-> 0, snapshot |-> View]
    /\ usedPredecessor = View

(* A reader can outlive a concurrent commit. The write fence reuses its
   captured predecessor only when the selected root still owns that revision.
   The normal validator can otherwise read the current root. *)
ObserveRoot ==
    /\ observedRoot' = [revision |-> Len(oracle), snapshot |-> View]
    /\ UNCHANGED <<sv, run, physical, executionRef, hv, usedPredecessor>>

Publish ==
    /\ Len(oracle) < MaxRevision
    /\ usedPredecessor' =
        IF compact /\ observedRoot.revision = Len(oracle)
        THEN observedRoot.snapshot ELSE View
    /\ UNCHANGED observedRoot
    /\ oracle' = Append(oracle, View')
    /\ IF compact THEN
          /\ facts' = facts \cup Parts(Len(oracle'), View, View')
          /\ packedThrough' = Len(oracle')
       ELSE UNCHANGED <<facts, packedThrough>>
    /\ UNCHANGED compact

Backfill ==
    /\ ~compact /\ packedThrough < Len(oracle)
    /\ packedThrough' = packedThrough + 1
    /\ facts' = facts \cup Parts(packedThrough', oracle[IF packedThrough = 0 THEN 1 ELSE packedThrough], oracle[packedThrough'])
    /\ UNCHANGED <<oracle, compact, sv, run, physical, executionRef, rv>>

SwitchWriter ==
    /\ ~compact /\ packedThrough = Len(oracle)
    /\ compact' = TRUE
    /\ UNCHANGED <<oracle, facts, packedThrough, sv, run, physical, executionRef, rv>>

CurrentActivities(t) == {a \in Activities : ThreadOf(a) = t /\ epochs[a] \in active}

Admit(a) ==
    /\ sandbox = "Resident" /\ physical
    /\ run[ThreadOf(a)] \in {"Absent", "Awaiting"}
    /\ CurrentActivities(ThreadOf(a)) = {}
    /\ Activity!OpenAt(a, Len(oracle) + 1)
    /\ UNCHANGED <<sandbox, config, generation, run, physical, executionRef>>
    /\ Publish

Start(a) ==
    /\ epochs[a] \in active /\ sandbox = "Resident" /\ physical
    /\ run[ThreadOf(a)] \in {"Absent", "Awaiting"}
    /\ executionRef[a].epoch = 0
    /\ executionRef' = [executionRef EXCEPT ![a] =
          [epoch |-> epochs[a], config |-> config, generation |-> generation]]
    /\ run' = [run EXCEPT ![ThreadOf(a)] = "Running"]
    /\ UNCHANGED <<sv, physical, hv, rv>>

Boundary(a, disposition) ==
    /\ epochs[a] \in active /\ run[ThreadOf(a)] = "Running"
    /\ run' = [run EXCEPT ![ThreadOf(a)] = disposition]
    /\ UNCHANGED <<sv, physical, executionRef, hv, rv>>

Settle(a) ==
    /\ Activity!Settle(a)
    /\ run[ThreadOf(a)] \in {"Awaiting", "Ended"}
    /\ UNCHANGED <<sandbox, config, generation, run, physical, executionRef>>
    /\ Publish

ConfigurationChange ==
    /\ config = 1 /\ active = {}
    /\ config' = 2 /\ UNCHANGED <<kv, sandbox, generation, run, physical, executionRef>>
    /\ Publish

EnvironmentStep(from, to) ==
    /\ sandbox = from /\ sandbox' = to /\ active = {}
    /\ generation' = IF from = "Restoring" THEN generation + 1 ELSE generation
    /\ UNCHANGED <<kv, config, run, physical, executionRef>>
    /\ Publish

ReleasePhysical ==
    /\ sandbox = "Disposing" /\ physical /\ active = {}
    /\ physical' = FALSE
    /\ UNCHANGED <<sv, run, executionRef, hv, rv>>

RestorePhysical ==
    /\ sandbox = "Restoring" /\ ~physical /\ active = {}
    /\ physical' = TRUE
    /\ UNCHANGED <<sv, run, executionRef, hv, rv>>

Next ==
    \/ Backfill \/ SwitchWriter \/ ConfigurationChange \/ ObserveRoot
    \/ \E a \in Activities:
         \/ Admit(a) \/ Start(a) \/ Settle(a)
         \/ \E d \in {"Awaiting", "Ended"} : Boundary(a, d)
         \/ Activity!ReplaySettle(a) /\ UNCHANGED <<sandbox, config, generation, run, physical, executionRef, hv, rv>>
    \/ EnvironmentStep("Resident", "Quiescing")
    \/ EnvironmentStep("Quiescing", "Checkpointed")
    \/ EnvironmentStep("Checkpointed", "Disposing")
    \/ ReleasePhysical
    \/ ~physical /\ EnvironmentStep("Disposing", "Hibernated")
    \/ EnvironmentStep("Hibernated", "Restoring")
    \/ RestorePhysical
    \/ physical /\ EnvironmentStep("Restoring", "Resident")

Spec == Init /\ [][Next]_vars

Safety ==
    /\ Activity!ActiveEpochHasExactReceipt
    /\ Activity!SettledActivityHasDurableReceipt
    /\ oracle[Len(oracle)] = View
    /\ usedPredecessor = oracle[IF Len(oracle) = 1 THEN 1 ELSE Len(oracle) - 1]
    /\ compact => packedThrough = Len(oracle)
    /\ \A r \in 1..packedThrough : \A k \in Fields : At(r, k) = oracle[r][k]
    /\ \A a \in Activities :
         IF executionRef[a].epoch = 0 THEN TRUE
         ELSE LET binding == executionRef[a] IN
             /\ binding.epoch = epochs[a]
             /\ oracle[binding.epoch].config = binding.config
             /\ oracle[binding.epoch].generation = binding.generation
    /\ \A t \in Threads: run[t] = "Running" => CurrentActivities(t) # {}
    /\ sandbox # "Resident" => active = {}
    /\ ~physical => sandbox \in {"Disposing", "Hibernated", "Restoring"}

\* Used by the witness config. The simultaneous activities and the crash
\* window with a completed external release both occur in the search.
NoConcurrentActivities == Cardinality(active) < 2
NoReleaseBeforeCommit == ~(sandbox = "Disposing" /\ ~physical)
===============================================================================
