------------------ MODULE ManagedCredentialRollout ------------------
EXTENDS Naturals, FiniteSets, TLC

CONSTANT MaxRevision
ASSUME MaxRevision \in Nat /\ MaxRevision >= 3

Targets == {1, 2}

Lifecycles == {"Active", "Archived", "Deleted"}
Operations == {"Update", "Archive", "Delete"}
EventSet == [revision: 2..MaxRevision, lifecycle: Lifecycles]

VARIABLE sourceRevision, childRevision, lifecycle,
         pendingOperation, pendingExpectedSource, pendingExpectedChild,
         committed, outbox, adopted, acknowledged,
         deliveryPhase, deliveryEvent,
         serviceRevision, serviceLifecycle, serviceBusy, serviceArchived, processUp,
         staleWriterRejected, failedDeliverySeen, duplicateDeliverySeen

vars == <<sourceRevision, childRevision, lifecycle,
          pendingOperation, pendingExpectedSource, pendingExpectedChild,
          committed, outbox, adopted, acknowledged,
          deliveryPhase, deliveryEvent,
          serviceRevision, serviceLifecycle, serviceBusy, serviceArchived, processUp,
          staleWriterRejected, failedDeliverySeen, duplicateDeliverySeen>>

NoEvent == [revision |-> 1, lifecycle |-> "Active"]

Init == /\ sourceRevision = 1 /\ childRevision = 1
        /\ lifecycle = "Active" /\ pendingOperation = "None"
        /\ pendingExpectedSource = 1 /\ pendingExpectedChild = 1
        /\ committed = {} /\ outbox = {} /\ adopted = {} /\ acknowledged = {}
        /\ deliveryPhase = "None" /\ deliveryEvent = NoEvent
        /\ serviceRevision = [t \in Targets |-> 1] /\ serviceLifecycle = [t \in Targets |-> "Active"]
        /\ serviceBusy = {} /\ serviceArchived = {} /\ processUp = TRUE
        /\ staleWriterRejected = FALSE /\ failedDeliverySeen = FALSE
        /\ duplicateDeliverySeen = FALSE

LifecycleAllows(op) ==
    \/ lifecycle = "Active" /\ op \in Operations
    \/ lifecycle = "Archived" /\ op = "Delete"

Begin(op, expectedSource, expectedChild) ==
    /\ processUp /\ pendingOperation = "None" /\ op \in Operations
    /\ LifecycleAllows(op)
    /\ expectedSource \in 1..MaxRevision /\ expectedChild \in 1..MaxRevision
    /\ pendingOperation' = op
    /\ pendingExpectedSource' = expectedSource
    /\ pendingExpectedChild' = expectedChild
    /\ UNCHANGED <<sourceRevision, childRevision, lifecycle, committed,
                    outbox, adopted, acknowledged, deliveryPhase,
                    deliveryEvent, serviceRevision, serviceLifecycle,
                    serviceBusy, serviceArchived, processUp, staleWriterRejected,
                    failedDeliverySeen, duplicateDeliverySeen>>

NextLifecycle ==
    CASE pendingOperation = "Update" -> "Active"
      [] pendingOperation = "Archive" -> "Archived"
      [] pendingOperation = "Delete" -> "Deleted"

\* Idle writer coordinates are unobservable. Canonicalizing them after the
\* command closes removes equivalent TLC states without restricting commands.
Commit ==
    /\ processUp /\ pendingOperation # "None"
    /\ pendingExpectedSource = sourceRevision
    /\ pendingExpectedChild = childRevision
    /\ sourceRevision < MaxRevision /\ childRevision < MaxRevision
    /\ LET event == [revision |-> sourceRevision + 1, lifecycle |-> NextLifecycle]
       IN /\ sourceRevision' = sourceRevision + 1
          /\ childRevision' = childRevision + 1
          /\ lifecycle' = NextLifecycle
          /\ committed' = committed \cup {event}
          /\ outbox' = outbox \cup {event}
    /\ pendingOperation' = "None"
    /\ pendingExpectedSource' = 1 /\ pendingExpectedChild' = 1
    /\ UNCHANGED <<adopted,
                    acknowledged, deliveryPhase, deliveryEvent,
                    serviceRevision, serviceLifecycle, serviceBusy, serviceArchived,
                    processUp, staleWriterRejected, failedDeliverySeen,
                    duplicateDeliverySeen>>

RejectStaleWriter ==
    /\ processUp /\ pendingOperation # "None"
    /\ (pendingExpectedSource # sourceRevision
        \/ pendingExpectedChild # childRevision
        \/ sourceRevision = MaxRevision
        \/ childRevision = MaxRevision)
    /\ pendingOperation' = "None"
    /\ pendingExpectedSource' = 1 /\ pendingExpectedChild' = 1 /\ staleWriterRejected' = TRUE
    /\ UNCHANGED <<sourceRevision, childRevision, lifecycle,
                    committed,
                    outbox, adopted, acknowledged, deliveryPhase,
                    deliveryEvent, serviceRevision, serviceLifecycle,
                    serviceBusy, serviceArchived, processUp, failedDeliverySeen,
                    duplicateDeliverySeen>>

SetBusy(target, value) ==
    /\ target \in Targets \ serviceArchived /\ value \in BOOLEAN
    /\ serviceBusy' = IF value THEN serviceBusy \cup {target} ELSE serviceBusy \ {target}
    /\ UNCHANGED <<sourceRevision, childRevision, lifecycle,
                    pendingOperation, pendingExpectedSource,
                    pendingExpectedChild, committed, outbox, adopted,
                    acknowledged, deliveryPhase, deliveryEvent,
                    serviceRevision, serviceLifecycle, serviceArchived, processUp,
                    staleWriterRejected, failedDeliverySeen,
                    duplicateDeliverySeen>>

BecomeAvailable(target) ==
    /\ processUp /\ target \in serviceBusy
    /\ SetBusy(target, FALSE)

\* Archived target coordinates are unobservable once terminal; canonicalizing
\* them removes equivalent TLC states without restricting archive timing.
ArchiveSession(target) ==
    /\ processUp /\ target \in Targets \ serviceArchived
    /\ serviceArchived' = serviceArchived \cup {target}
    /\ serviceBusy' = serviceBusy \ {target}
    /\ serviceRevision' = [serviceRevision EXCEPT ![target] = 1]
    /\ serviceLifecycle' = [serviceLifecycle EXCEPT ![target] = "Active"]
    /\ UNCHANGED <<sourceRevision, childRevision, lifecycle,
                    pendingOperation, pendingExpectedSource,
                    pendingExpectedChild, committed, outbox, adopted,
                    acknowledged, deliveryPhase, deliveryEvent,
                    processUp, staleWriterRejected, failedDeliverySeen,
                    duplicateDeliverySeen>>

AttemptDelivery(event) ==
    /\ processUp /\ deliveryPhase = "None"
    /\ event \in outbox
    /\ deliveryPhase' = "Attempted" /\ deliveryEvent' = event
    /\ UNCHANGED <<sourceRevision, childRevision, lifecycle,
                    pendingOperation, pendingExpectedSource,
                    pendingExpectedChild, committed, outbox, adopted,
                    acknowledged, serviceRevision, serviceLifecycle,
                    serviceBusy, serviceArchived, processUp, staleWriterRejected,
                    failedDeliverySeen, duplicateDeliverySeen>>

DeliveryFailed ==
    /\ deliveryPhase = "Attempted"
    /\ deliveryPhase' = "None" /\ deliveryEvent' = NoEvent
    /\ failedDeliverySeen' = TRUE
    /\ UNCHANGED <<sourceRevision, childRevision, lifecycle,
                    pendingOperation, pendingExpectedSource,
                    pendingExpectedChild, committed, outbox, adopted,
                    acknowledged, serviceRevision, serviceLifecycle,
                    serviceBusy, serviceArchived, processUp, staleWriterRejected,
                    duplicateDeliverySeen>>

\* Session adoption is independent per target. One busy/failed target never
\* prevents its sibling from adopting, and only live (non-archived) targets
\* can block ACK. A busy target adopts hot Update rotations through claimed
\* realization without waiting for Idle; revocation still waits for Idle or archive.
AdoptTarget(target) ==
    /\ processUp /\ target \in Targets \ (serviceBusy \cup serviceArchived)
    /\ deliveryPhase = "Attempted" /\ deliveryEvent \in outbox
    /\ serviceRevision[target] < sourceRevision
    /\ serviceRevision' = [serviceRevision EXCEPT ![target] = sourceRevision]
    /\ serviceLifecycle' = [serviceLifecycle EXCEPT ![target] = lifecycle]
    /\ UNCHANGED <<sourceRevision, childRevision, lifecycle,
                    pendingOperation, pendingExpectedSource, pendingExpectedChild,
                    committed, outbox, acknowledged, adopted, deliveryPhase,
                    deliveryEvent, serviceBusy, serviceArchived, processUp,
                    staleWriterRejected, failedDeliverySeen, duplicateDeliverySeen>>

AdoptClaimedTarget(target) ==
    /\ processUp /\ target \in serviceBusy \ serviceArchived
    /\ lifecycle = "Active"
    /\ serviceRevision[target] < sourceRevision
    /\ serviceRevision' = [serviceRevision EXCEPT ![target] = sourceRevision]
    /\ serviceLifecycle' = [serviceLifecycle EXCEPT ![target] = lifecycle]
    /\ UNCHANGED <<sourceRevision, childRevision, lifecycle,
                    pendingOperation, pendingExpectedSource, pendingExpectedChild,
                    committed, outbox, acknowledged, adopted, deliveryPhase,
                    deliveryEvent, serviceBusy, serviceArchived, processUp,
                    staleWriterRejected, failedDeliverySeen, duplicateDeliverySeen>>

AdoptDelivery ==
    /\ processUp /\ deliveryPhase = "Attempted"
    /\ deliveryEvent \in outbox
    /\ \A target \in Targets \ serviceArchived: serviceRevision[target] >= deliveryEvent.revision
    /\ deliveryPhase' = "Adopted"
    /\ adopted' = adopted \cup {deliveryEvent}
    /\ UNCHANGED <<sourceRevision, childRevision, lifecycle,
                    pendingOperation, pendingExpectedSource, pendingExpectedChild,
                    committed, outbox, acknowledged, serviceRevision, serviceLifecycle,
                    deliveryEvent, serviceBusy, serviceArchived, processUp,
                    staleWriterRejected, failedDeliverySeen, duplicateDeliverySeen>>

AckCommit ==
    /\ processUp /\ deliveryPhase = "Adopted"
    /\ deliveryEvent \in outbox /\ deliveryEvent \in adopted
    /\ \A target \in Targets \ serviceArchived: serviceRevision[target] >= deliveryEvent.revision
    /\ acknowledged' = acknowledged \cup {deliveryEvent}
    /\ outbox' = outbox \ {deliveryEvent}
    /\ deliveryPhase' = "None" /\ deliveryEvent' = NoEvent
    /\ UNCHANGED <<sourceRevision, childRevision, lifecycle,
                    pendingOperation, pendingExpectedSource,
                    pendingExpectedChild, committed, adopted,
                    serviceRevision, serviceLifecycle, serviceBusy, serviceArchived,
                    processUp, staleWriterRejected, failedDeliverySeen,
                    duplicateDeliverySeen>>

\* A response lost after AckCommit may be delivered again by an upstream
\* sender. It reselects current truth but cannot recreate or remove an outbox row.
DuplicateDelivery(event) ==
    /\ processUp /\ event \in acknowledged
    /\ duplicateDeliverySeen' = TRUE
    /\ UNCHANGED <<sourceRevision, childRevision, lifecycle,
                    pendingOperation, pendingExpectedSource,
                    pendingExpectedChild, committed, outbox, adopted,
                    acknowledged, deliveryPhase, deliveryEvent, serviceBusy,
                    serviceArchived, processUp, staleWriterRejected, failedDeliverySeen,
                    serviceRevision, serviceLifecycle>>

\* Crash after adoption but before the local ack forgets only the in-flight
\* delivery cursor. Durable service adoption and the outbox event both survive,
\* so restart retries the same event.
Crash ==
    /\ processUp /\ processUp' = FALSE
    /\ deliveryPhase' = "None" /\ deliveryEvent' = NoEvent
    /\ UNCHANGED <<sourceRevision, childRevision, lifecycle,
                    pendingOperation, pendingExpectedSource,
                    pendingExpectedChild, committed, outbox, adopted,
                    acknowledged, serviceRevision, serviceLifecycle,
                    serviceBusy, serviceArchived, staleWriterRejected, failedDeliverySeen,
                    duplicateDeliverySeen>>

Restart ==
    /\ ~processUp /\ processUp' = TRUE
    /\ UNCHANGED <<sourceRevision, childRevision, lifecycle,
                    pendingOperation, pendingExpectedSource,
                    pendingExpectedChild, committed, outbox, adopted,
                    acknowledged, deliveryPhase, deliveryEvent,
                    serviceRevision, serviceLifecycle, serviceBusy, serviceArchived,
                    staleWriterRejected, failedDeliverySeen,
                    duplicateDeliverySeen>>

BeginAny ==
    \E op \in Operations, source \in 1..MaxRevision, child \in 1..MaxRevision:
        Begin(op, source, child)
AttemptAny == \E event \in EventSet: AttemptDelivery(event)
DuplicateAny == \E event \in EventSet: DuplicateDelivery(event)

Next == BeginAny \/ Commit \/ RejectStaleWriter
        \/ (\E target \in Targets, value \in BOOLEAN: SetBusy(target, value))
        \/ (\E target \in Targets: AdoptTarget(target))
        \/ AttemptAny \/ DeliveryFailed \/ AdoptDelivery \/ AckCommit
        \/ DuplicateAny \/ Crash \/ Restart

TypeOK == /\ sourceRevision \in 1..MaxRevision
          /\ childRevision \in 1..MaxRevision
          /\ lifecycle \in Lifecycles
          /\ pendingOperation \in Operations \cup {"None"}
          /\ pendingExpectedSource \in 1..MaxRevision
          /\ pendingExpectedChild \in 1..MaxRevision
          /\ committed \subseteq EventSet /\ outbox \subseteq EventSet
          /\ adopted \subseteq EventSet /\ acknowledged \subseteq EventSet
          /\ deliveryPhase \in {"None", "Attempted", "Adopted"}
          /\ deliveryEvent \in EventSet \cup {NoEvent}
          /\ serviceRevision \in [Targets -> 1..MaxRevision]
          /\ serviceLifecycle \in [Targets -> Lifecycles]
          /\ serviceBusy \subseteq Targets /\ serviceArchived \subseteq Targets
          /\ serviceBusy \cap serviceArchived = {}
          /\ processUp \in BOOLEAN
          /\ staleWriterRejected \in BOOLEAN /\ failedDeliverySeen \in BOOLEAN
          /\ duplicateDeliverySeen \in BOOLEAN

CompleteOutboxAccounting == committed = outbox \cup acknowledged

AtomicPairFence == sourceRevision = childRevision
OutboxOnlyNamesCommittedFences == outbox \subseteq committed
AcknowledgedOnlyNamesCommittedFences == acknowledged \subseteq committed
AcknowledgedOnlyAfterAdoption == acknowledged \subseteq adopted
AdoptionCoversEveryNamedFence ==
    \A event \in adopted, target \in Targets \ serviceArchived:
        event.revision <= serviceRevision[target]
InFlightDeliveryIsDurable ==
    deliveryPhase \in {"Attempted", "Adopted"} => deliveryEvent \in outbox
ServiceNeverRunsAheadOfTruth == \A target \in Targets: serviceRevision[target] <= sourceRevision
DeletedIsAbsorbing == lifecycle = "Deleted" => pendingOperation = "None"
ArchivedOnlyTransitionsToDelete ==
    lifecycle = "Archived" /\ pendingOperation # "None"
        => pendingOperation = "Delete"
RevokedServiceNeverLeadsAuthority ==
    \A target \in Targets: serviceLifecycle[target] = "Deleted" => lifecycle = "Deleted"

RolloutSafety ==
    /\ TypeOK /\ CompleteOutboxAccounting /\ AtomicPairFence /\ OutboxOnlyNamesCommittedFences
    /\ AcknowledgedOnlyNamesCommittedFences /\ AcknowledgedOnlyAfterAdoption
    /\ AdoptionCoversEveryNamedFence /\ InFlightDeliveryIsDurable
    /\ ServiceNeverRunsAheadOfTruth /\ DeletedIsAbsorbing
    /\ ArchivedOnlyTransitionsToDelete /\ RevokedServiceNeverLeadsAuthority

Spec == Init /\ [][Next]_vars

AdoptAnyTarget(target) == AdoptTarget(target) \/ AdoptClaimedTarget(target)

\* Conditional progress: the process eventually stays up and every non-archived
\* target eventually settles so both updates and revocations can complete.
FairSpec ==
    /\ Spec
    /\ <>[](processUp /\ (serviceBusy \ serviceArchived = {}))
    /\ WF_vars(Restart)
    /\ SF_vars(Commit)
    /\ SF_vars(RejectStaleWriter)
    /\ \A target \in Targets: SF_vars(BecomeAvailable(target))
    /\ \A target \in Targets: SF_vars(AdoptTarget(target))
    /\ SF_vars(AttemptAny)
    /\ SF_vars(AdoptDelivery)
    /\ SF_vars(AckCommit)

\* Dedicated liveness check proving that hot Update rotations converge even
\* when target 1 stays permanently busy (never transitions to Idle) and target 2
\* may be archived at any time without ever adopting the latest revision.
BusyUpdateInit ==
    /\ sourceRevision = 1 /\ childRevision = 1
    /\ lifecycle = "Active" /\ pendingOperation = "None"
    /\ pendingExpectedSource = 1 /\ pendingExpectedChild = 1
    /\ committed = {} /\ outbox = {} /\ adopted = {} /\ acknowledged = {}
    /\ deliveryPhase = "None" /\ deliveryEvent = NoEvent
    /\ serviceRevision = [t \in Targets |-> 1] /\ serviceLifecycle = [t \in Targets |-> "Active"]
    /\ serviceBusy = {1} /\ serviceArchived = {} /\ processUp = TRUE
    /\ staleWriterRejected = FALSE /\ failedDeliverySeen = FALSE
    /\ duplicateDeliverySeen = FALSE

BeginUpdate ==
    \E source \in 1..MaxRevision, child \in 1..MaxRevision:
        Begin("Update", source, child)

BusyUpdateNext ==
    \/ BeginUpdate \/ Commit \/ RejectStaleWriter
    \/ (\E target \in Targets: ArchiveSession(target))
    \/ AdoptClaimedTarget(1)
    \/ AdoptTarget(2)
    \/ AttemptAny \/ DeliveryFailed \/ AdoptDelivery \/ AckCommit
    \/ DuplicateAny

BusyOrArchivedUpdateSpec ==
    /\ BusyUpdateInit /\ [][BusyUpdateNext]_vars
    /\ SF_vars(Commit)
    /\ SF_vars(RejectStaleWriter)
    /\ SF_vars(AdoptClaimedTarget(1))
    /\ SF_vars(AdoptTarget(2))
    /\ SF_vars(AttemptAny)
    /\ SF_vars(AdoptDelivery)
    /\ SF_vars(AckCommit)

\* Commit increases a revision bounded by MaxRevision, so only finitely many
\* events can be added. Complete drain after every nonempty observation is
\* equivalent to per-event eventual ACK under CompleteOutboxAccounting. This
\* avoids one redundant temporal product graph for each possible event value.
EveryCommittedEventEventuallyAcknowledged == outbox # {} ~> outbox = {}

\* An archived Session never strands an uncommitted or pending rollout even if
\* its last adopted revision stays behind the current credential revision.
SessionArchivedNeverBlocksRollout ==
    (\E t \in Targets: t \in serviceArchived /\ outbox # {}) ~> outbox = {}
=====================================================================
