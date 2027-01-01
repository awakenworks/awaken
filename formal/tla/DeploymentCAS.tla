-------------------------- MODULE DeploymentCAS --------------------------
EXTENDS Naturals, FiniteSets, TLC

CONSTANT Deployments, Replicas, Occurrences, NoReplica, NoOccurrence,
         MaxRevision, ScheduledCapacity, MaxLeaseEpoch

\* The bounded model uses the same model values for Deployment identities and
\* their one representative scheduled occurrence. Repeated real occurrences
\* use distinct durable claim ids but obey the same per-Deployment fencing.
OccurrenceDeployment(o) == o

Statuses == {"active", "paused", "archived"}
RunStates == {"none", "pending", "terminal"}

NoInFlight == [occ |-> NoOccurrence, epoch |-> 0]
NoWinner == [owner |-> NoReplica, epoch |-> 0]

ReplicaSymmetry == Permutations(Replicas)

VARIABLE present, revision, status, scheduled, observed,
         claims, runs, claimRevision, archived, staleRejected,
         runState, leaseOwner, leaseEpoch, leaseLive,
         inFlight, terminalWinner, terminalCommits

vars == <<present, revision, status, scheduled, observed,
          claims, runs, claimRevision, archived, staleRejected,
          runState, leaseOwner, leaseEpoch, leaseLive,
          inFlight, terminalWinner, terminalCommits>>

ScheduledCount(p, sch, st) ==
    Cardinality({d \in Deployments : p[d] /\ sch[d] /\ st[d] # "archived"})

Init ==
    /\ present = [d \in Deployments |-> FALSE]
    /\ revision = [d \in Deployments |-> 0]
    /\ status = [d \in Deployments |-> "active"]
    /\ scheduled = [d \in Deployments |-> FALSE]
    /\ observed = [r \in Replicas |-> [d \in Deployments |-> 0]]
    /\ claims = {}
    /\ runs = {}
    /\ claimRevision = [o \in Occurrences |-> 0]
    /\ archived = {}
    /\ staleRejected = FALSE
    /\ runState = [o \in Occurrences |-> "none"]
    /\ leaseOwner = [o \in Occurrences |-> NoReplica]
    /\ leaseEpoch = [o \in Occurrences |-> 0]
    /\ leaseLive = [o \in Occurrences |-> FALSE]
    /\ inFlight = [r \in Replicas |-> NoInFlight]
    /\ terminalWinner = [o \in Occurrences |-> NoWinner]
    /\ terminalCommits = [o \in Occurrences |-> 0]

Read(r, d) ==
    /\ observed' = [observed EXCEPT ![r][d] = revision[d]]
    /\ UNCHANGED <<present, revision, status, scheduled,
                    claims, runs, claimRevision, archived, staleRejected,
                    runState, leaseOwner, leaseEpoch, leaseLive,
                    inFlight, terminalWinner, terminalCommits>>

Create(d, isScheduled) ==
    /\ ~present[d]
    /\ ScheduledCount(
           [present EXCEPT ![d] = TRUE],
           [scheduled EXCEPT ![d] = isScheduled],
           status) <= ScheduledCapacity
    /\ present' = [present EXCEPT ![d] = TRUE]
    /\ revision' = [revision EXCEPT ![d] = 0]
    /\ status' = [status EXCEPT ![d] = "active"]
    /\ scheduled' = [scheduled EXCEPT ![d] = isScheduled]
    /\ UNCHANGED <<observed, claims, runs, claimRevision, archived, staleRejected,
                    runState, leaseOwner, leaseEpoch, leaseLive,
                    inFlight, terminalWinner, terminalCommits>>

Write(r, d, nextStatus, nextScheduled) ==
    /\ present[d]
    /\ status[d] # "archived"
    /\ observed[r][d] = revision[d]
    /\ revision[d] < MaxRevision
    /\ nextStatus \in Statuses
    /\ ScheduledCount(
           present,
           [scheduled EXCEPT ![d] = nextScheduled],
           [status EXCEPT ![d] = nextStatus]) <= ScheduledCapacity
    /\ revision' = [revision EXCEPT ![d] = @ + 1]
    /\ status' = [status EXCEPT ![d] = nextStatus]
    /\ scheduled' = [scheduled EXCEPT ![d] = nextScheduled]
    /\ archived' = IF nextStatus = "archived" THEN archived \cup {d} ELSE archived
    /\ UNCHANGED <<present, observed, claims, runs, claimRevision, staleRejected,
                    runState, leaseOwner, leaseEpoch, leaseLive,
                    inFlight, terminalWinner, terminalCommits>>

StaleWrite(r, d) ==
    /\ present[d]
    /\ observed[r][d] # revision[d]
    /\ staleRejected' = TRUE
    /\ UNCHANGED <<present, revision, status, scheduled, observed,
                    claims, runs, claimRevision, archived,
                    runState, leaseOwner, leaseEpoch, leaseLive,
                    inFlight, terminalWinner, terminalCommits>>

\* Atomically claim occurrence o, advance Deployment revision, insert the
\* pending DeploymentRun, mint epoch 1 exclusive launch lease for r, and mark r
\* in-flight at epoch 1.
Claim(r, o) ==
    LET d == OccurrenceDeployment(o) IN
    /\ present[d]
    /\ status[d] = "active"
    /\ scheduled[d]
    /\ o \notin claims
    /\ runState[o] = "none"
    /\ inFlight[r] = NoInFlight
    /\ observed[r][d] = revision[d]
    /\ revision[d] < MaxRevision
    /\ revision' = [revision EXCEPT ![d] = @ + 1]
    /\ claims' = claims \cup {o}
    /\ runs' = runs \cup {o}
    /\ claimRevision' = [claimRevision EXCEPT ![o] = revision[d] + 1]
    /\ runState' = [runState EXCEPT ![o] = "pending"]
    /\ leaseOwner' = [leaseOwner EXCEPT ![o] = r]
    /\ leaseEpoch' = [leaseEpoch EXCEPT ![o] = 1]
    /\ leaseLive' = [leaseLive EXCEPT ![o] = TRUE]
    /\ inFlight' = [inFlight EXCEPT ![r] = [occ |-> o, epoch |-> 1]]
    /\ UNCHANGED <<present, status, scheduled, observed, archived, staleRejected,
                    terminalWinner, terminalCommits>>

StaleClaim(r, o) ==
    LET d == OccurrenceDeployment(o) IN
    /\ present[d]
    /\ observed[r][d] # revision[d]
    /\ staleRejected' = TRUE
    /\ UNCHANGED <<present, revision, status, scheduled, observed,
                    claims, runs, claimRevision, archived,
                    runState, leaseOwner, leaseEpoch, leaseLive,
                    inFlight, terminalWinner, terminalCommits>>

\* Wall clock advances past expires_at_ms while a pending run's launch is still
\* in-flight; the durable lease becomes eligible for peer takeover.
ExpireLease(o) ==
    /\ runState[o] = "pending"
    /\ leaseLive[o]
    /\ leaseLive' = [leaseLive EXCEPT ![o] = FALSE]
    /\ UNCHANGED <<present, revision, status, scheduled, observed,
                    claims, runs, claimRevision, archived, staleRejected,
                    runState, leaseOwner, leaseEpoch, inFlight,
                    terminalWinner, terminalCommits>>

\* Transient launcher Unavailable releases the current owner's lease immediately
\* and consumes the owner's in-flight launch attempt so the next tick recovers.
ReleaseLease(r, o) ==
    /\ runState[o] = "pending"
    /\ leaseOwner[o] = r
    /\ inFlight[r].occ = o
    /\ inFlight[r].epoch = leaseEpoch[o]
    /\ leaseOwner' = [leaseOwner EXCEPT ![o] = NoReplica]
    /\ leaseLive' = [leaseLive EXCEPT ![o] = FALSE]
    /\ inFlight' = [inFlight EXCEPT ![r] = NoInFlight]
    /\ UNCHANGED <<present, revision, status, scheduled, observed,
                    claims, runs, claimRevision, archived, staleRejected,
                    runState, leaseEpoch, terminalWinner, terminalCommits>>

\* A replica takes over a pending run ONLY when no active lease holds it
\* (explicitly released or expired), advancing the monotonic fencing epoch.
TakeoverPending(r, o) ==
    /\ runState[o] = "pending"
    /\ (leaseOwner[o] = NoReplica \/ ~leaseLive[o])
    /\ leaseEpoch[o] < MaxLeaseEpoch
    /\ inFlight[r] = NoInFlight
    /\ leaseEpoch' = [leaseEpoch EXCEPT ![o] = @ + 1]
    /\ leaseOwner' = [leaseOwner EXCEPT ![o] = r]
    /\ leaseLive' = [leaseLive EXCEPT ![o] = TRUE]
    /\ inFlight' = [inFlight EXCEPT ![r] = [occ |-> o, epoch |-> leaseEpoch[o] + 1]]
    /\ UNCHANGED <<present, revision, status, scheduled, observed,
                    claims, runs, claimRevision, archived, staleRejected,
                    runState, terminalWinner, terminalCommits>>

\* Fenced terminal commit: succeeds ONLY while the run is pending and the
\* committing replica's in-flight (owner, epoch) matches the durable lease.
FinishLeased(r, o) ==
    /\ runState[o] = "pending"
    /\ leaseOwner[o] = r
    /\ inFlight[r].occ = o
    /\ inFlight[r].epoch = leaseEpoch[o]
    /\ runState' = [runState EXCEPT ![o] = "terminal"]
    /\ leaseOwner' = [leaseOwner EXCEPT ![o] = NoReplica]
    /\ leaseLive' = [leaseLive EXCEPT ![o] = FALSE]
    /\ inFlight' = [inFlight EXCEPT ![r] = NoInFlight]
    /\ terminalWinner' = [terminalWinner EXCEPT ![o] = [owner |-> r, epoch |-> leaseEpoch[o]]]
    /\ terminalCommits' = [terminalCommits EXCEPT ![o] = @ + 1]
    /\ UNCHANGED <<present, revision, status, scheduled, observed,
                    claims, runs, claimRevision, archived, staleRejected,
                    leaseEpoch>>

\* A stalled replica returning after a peer takeover or terminal commit is
\* rejected fail-closed without mutating runState, durable lease, or winner.
StaleFinish(r, o) ==
    /\ inFlight[r].occ = o
    /\ inFlight[r].epoch > 0
    /\ (inFlight[r].epoch < leaseEpoch[o] \/ runState[o] = "terminal")
    /\ staleRejected' = TRUE
    /\ inFlight' = [inFlight EXCEPT ![r] = NoInFlight]
    /\ UNCHANGED <<present, revision, status, scheduled, observed,
                    claims, runs, claimRevision, archived,
                    runState, leaseOwner, leaseEpoch, leaseLive,
                    terminalWinner, terminalCommits>>

Next ==
    \/ \E r \in Replicas, d \in Deployments : Read(r, d)
    \/ \E d \in Deployments, s \in BOOLEAN : Create(d, s)
    \/ \E r \in Replicas, d \in Deployments,
          st \in Statuses, s \in BOOLEAN : Write(r, d, st, s)
    \/ \E r \in Replicas, d \in Deployments : StaleWrite(r, d)
    \/ \E r \in Replicas, o \in Occurrences : Claim(r, o)
    \/ \E r \in Replicas, o \in Occurrences : StaleClaim(r, o)
    \/ \E o \in Occurrences : ExpireLease(o)
    \/ \E r \in Replicas, o \in Occurrences : ReleaseLease(r, o)
    \/ \E r \in Replicas, o \in Occurrences : TakeoverPending(r, o)
    \/ \E r \in Replicas, o \in Occurrences : FinishLeased(r, o)
    \/ \E r \in Replicas, o \in Occurrences : StaleFinish(r, o)

TypeOK ==
    /\ present \in [Deployments -> BOOLEAN]
    /\ revision \in [Deployments -> 0..MaxRevision]
    /\ status \in [Deployments -> Statuses]
    /\ scheduled \in [Deployments -> BOOLEAN]
    /\ observed \in [Replicas -> [Deployments -> 0..MaxRevision]]
    /\ claims \subseteq Occurrences
    /\ runs \subseteq Occurrences
    /\ claimRevision \in [Occurrences -> 0..MaxRevision]
    /\ archived \subseteq Deployments
    /\ staleRejected \in BOOLEAN
    /\ runState \in [Occurrences -> RunStates]
    /\ leaseOwner \in [Occurrences -> Replicas \cup {NoReplica}]
    /\ leaseEpoch \in [Occurrences -> 0..MaxLeaseEpoch]
    /\ leaseLive \in [Occurrences -> BOOLEAN]
    /\ inFlight \in [Replicas -> [occ : Occurrences \cup {NoOccurrence}, epoch : 0..MaxLeaseEpoch]]
    /\ terminalWinner \in [Occurrences -> [owner : Replicas \cup {NoReplica}, epoch : 0..MaxLeaseEpoch]]
    /\ terminalCommits \in [Occurrences -> 0..MaxLeaseEpoch]

ScheduledCapacityNeverExceeded ==
    ScheduledCount(present, scheduled, status) <= ScheduledCapacity

ClaimAndRunCommitAtomically ==
    /\ claims = runs
    /\ \A o \in Occurrences : (o \in runs) <=> (runState[o] # "none")

EveryClaimIsRevisionFenced ==
    \A o \in claims :
        /\ claimRevision[o] > 0
        /\ claimRevision[o] <= revision[OccurrenceDeployment(o)]

ArchiveIsAbsorbing == \A d \in archived : status[d] = "archived"

AbsentRowsHaveNoClaims ==
    \A o \in claims : present[OccurrenceDeployment(o)]

SingleActiveLeaseHolder ==
    \A o \in Occurrences :
        leaseLive[o] =>
            /\ runState[o] = "pending"
            /\ leaseOwner[o] \in Replicas
            /\ leaseEpoch[o] > 0
            /\ Cardinality({r \in Replicas :
                   inFlight[r].occ = o /\ inFlight[r].epoch = leaseEpoch[o]}) <= 1
            /\ \A r \in Replicas :
                   (inFlight[r].occ = o /\ inFlight[r].epoch = leaseEpoch[o]) =>
                       r = leaseOwner[o]

TerminalCommitIsFenced ==
    \A o \in Occurrences :
        /\ terminalCommits[o] <= 1
        /\ (runState[o] = "terminal") <=> (terminalCommits[o] = 1)
        /\ (runState[o] = "terminal") =>
               /\ terminalWinner[o].owner \in Replicas
               /\ terminalWinner[o].epoch = leaseEpoch[o]
               /\ terminalWinner[o].epoch > 0
        /\ (runState[o] # "terminal") =>
               /\ terminalWinner[o].owner = NoReplica
               /\ terminalWinner[o].epoch = 0

TerminalRunHasNoActiveLease ==
    \A o \in Occurrences :
        runState[o] = "terminal" =>
            /\ leaseOwner[o] = NoReplica
            /\ ~leaseLive[o]

Spec == Init /\ [][Next]_vars
=============================================================================
