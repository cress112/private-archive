------------------------------ MODULE IndexPublish ------------------------------
EXTENDS ArchiveRules

VARIABLE p

Clients == 1..2
Operations == {"data", "reconcile"}
DataResults == {"pending", "success", "failure", "cancelled"}
SaveResults == {"pending", "saved", "unknown", "conflict", "no-baseline", "no-change"}

Init ==
    \E initialRev \in 0..1, operations \in [Clients -> Operations] :
      p = [remoteRev |-> initialRev, initialRev |-> initialRev, commits |-> {},
           jobs |-> [c \in Clients |->
              [phase |-> "start", kind |-> operations[c], baseline |-> 0,
               load |-> "pending", dirty |-> FALSE, data |-> "pending",
               attempts |-> 0, saved |-> "pending"]]]

\* A 304 supplies a valid immutable cached snapshot for the current ETag.
\* A missing remote file supplies baseline 0 and a new empty working copy.
Load(c, source) ==
    /\ p.jobs[c].phase = "start"
    /\ source = "cache-304" => p.remoteRev # 0
    /\ p' = [p EXCEPT !.jobs[c].phase = "work", !.jobs[c].load = source,
                       !.jobs[c].baseline = IF source = "failed" THEN 0 ELSE p.remoteRev]

StageChanges(c) ==
    /\ p.jobs[c].phase = "work"
    /\ p.jobs[c].load # "failed"
    /\ ~p.jobs[c].dirty
    /\ p' = [p EXCEPT !.jobs[c].dirty = TRUE]

FinishData(c, result) ==
    /\ p.jobs[c].phase = "work"
    /\ p' = [p EXCEPT !.jobs[c].phase = "finish", !.jobs[c].data = result]

NoPut(c) ==
    LET job == p.jobs[c]
    IN /\ job.phase = "finish"
       /\ job.load = "failed" \/ ~job.dirty
       /\ p' = [p EXCEPT !.jobs[c].phase = "end",
                          !.jobs[c].saved = IF job.load = "failed" THEN "no-baseline" ELSE "no-change"]

Publish(c, reply) ==
    LET job == p.jobs[c]
        matches == job.baseline = p.remoteRev
        didWrite == reply \in {"confirmed", "lost-after-write"}
    IN /\ job.phase = "finish"
       /\ job.load # "failed" /\ job.dirty
       /\ IF matches THEN reply # "conflict" ELSE reply = "conflict"
       /\ p' = [p EXCEPT !.jobs[c].phase = "end",
                          !.jobs[c].attempts = @ + 1,
                          !.jobs[c].saved = CASE reply = "confirmed" -> "saved"
                                               [] reply = "conflict" -> "conflict"
                                               [] OTHER -> "unknown",
                          !.remoteRev = IF didWrite THEN @ + 1 ELSE @,
                          !.commits = IF didWrite
                              THEN @ \cup {[client |-> c, expected |-> job.baseline,
                                             actual |-> p.remoteRev, reply |-> reply]}
                              ELSE @]

Next ==
    \E c \in Clients :
      \/ \E source \in {"fetch", "cache-304", "failed"} : Load(c, source)
      \/ StageChanges(c) \/ NoPut(c)
      \/ \E result \in DataResults \ {"pending"} : FinishData(c, result)
      \/ \E reply \in {"confirmed", "lost-after-write", "lost-before-write", "conflict"} :
            Publish(c, reply)

Spec == Init /\ [][Next]_p

FinalResult(job) ==
    IF job.kind = "reconcile" /\ job.data = "success"
         /\ job.saved \in {"unknown", "conflict", "no-baseline"}
    THEN "failure"
    ELSE job.data

TypeOK ==
    /\ p.remoteRev \in 0..3
    /\ p.initialRev \in 0..1
    /\ p.jobs \in [Clients -> [phase : {"start", "work", "finish", "end"},
                              kind : Operations, baseline : 0..3,
                              load : {"pending", "fetch", "cache-304", "failed"},
                              dirty : BOOLEAN, data : DataResults,
                              attempts : 0..1, saved : SaveResults]]
    /\ p.commits \subseteq [client : Clients, expected : 0..3, actual : 0..3, reply : {"confirmed", "lost-after-write"}]

ConditionalWritesOnly ==
    /\ \A receipt \in p.commits : receipt.expected = receipt.actual
    /\ \A first, second \in p.commits : first.actual = second.actual => first = second
    /\ p.remoteRev = p.initialRev + Cardinality(p.commits)

NoBaselineOrCleanNeverWrites ==
    \A c \in Clients :
        (p.jobs[c].load = "failed" \/ ~p.jobs[c].dirty) => p.jobs[c].attempts = 0

UnknownIsNotConfirmed ==
    \A c \in Clients :
       (p.jobs[c].saved = "saved") <=>
           (\E receipt \in p.commits : receipt.client = c /\ receipt.reply = "confirmed")

ResultsStayIndependent ==
    \A c \in Clients :
      LET job == p.jobs[c]
      IN /\ job.kind = "data" => FinalResult(job) = job.data
         /\ job.kind = "reconcile" /\ job.phase = "end" /\ FinalResult(job) = "success" =>
                  job.saved \in {"saved", "no-change"}

NoRetryAfterPublish ==
    [][\A c \in Clients : p.jobs[c].phase = "end" => p.jobs[c]' = p.jobs[c]]_p
=============================================================================
