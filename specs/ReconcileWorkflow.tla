-------------------------- MODULE ReconcileWorkflow -----------------------------
EXTENDS ArchiveRules

VARIABLE r

Keys == 1..4
Scope == {1, 2, 3}
Ignored == {3}
Eligibility == Scope \ Ignored
StoreCases == {"nonempty", "empty", "all-ignored"}

StoreKeys == CASE r.scenario = "nonempty" -> {1, 3, 4}
               [] r.scenario = "all-ignored" -> {3, 4}
               [] OTHER -> {4}
Visible == StoreKeys \cap Eligibility
SkippedFound == (StoreKeys \cap Scope \cap Ignored) # {}

\* old denotes a row at or below the scan's starting revision.
\* new denotes a row updated during the scan, by this scan or a concurrent job.
Rows == {"absent", "old", "new"}
IndexKeys == {k \in Keys : r.rows[k] # "absent"}

Init ==
    \E scenario \in StoreCases :
      r = [scenario |-> scenario, pc |-> "scan", seen |-> {},
           rows |-> [k \in Keys |-> IF k = 1 THEN "absent" ELSE "old"],
           concurrent |-> {}, removed |-> {}, protectedAtPrune |-> {},
           displayed |-> {}, result |-> "pending"]

Observe(k) ==
    /\ r.pc = "scan"
    /\ k \in Visible \ r.seen
    /\ r' = [r EXCEPT !.seen = @ \cup {k}, !.rows[k] = "new"]

ConcurrentUpsert(k) ==
    /\ r.pc = "scan"
    /\ k \notin r.concurrent
    /\ r' = [r EXCEPT !.concurrent = @ \cup {k}, !.rows[k] = "new"]

Fail(result) ==
    /\ r.pc = "scan"
    /\ r' = [r EXCEPT !.pc = "end", !.result = result]

Complete ==
    /\ r.pc = "scan"
    /\ r.seen = Visible
    /\ IF r.seen = {} /\ SkippedFound
       THEN r' = [r EXCEPT !.pc = "end", !.result = "failure"]
       ELSE LET stale == {k \in Eligibility \ r.seen : r.rows[k] = "old"}
            IN r' = [r EXCEPT !.pc = "end", !.result = "success",
                              !.removed = stale,
                              !.protectedAtPrune = {k \in Keys : r.rows[k] = "new"},
                              !.rows = [k \in Keys |-> IF k \in stale THEN "absent" ELSE r.rows[k]]]

\* The GUI reload and the CLI listing use the same local projection.
Reload ==
    /\ r.displayed # IndexKeys
    /\ r' = [r EXCEPT !.displayed = IndexKeys]

Next ==
    \/ \E k \in Keys : Observe(k) \/ ConcurrentUpsert(k)
    \/ Complete \/ Reload
    \/ \E result \in {"failure", "cancelled"} : Fail(result)

Spec == Init /\ [][Next]_r

TypeOK ==
    /\ r.scenario \in StoreCases
    /\ r.pc \in {"scan", "end"}
    /\ r.result \in {"pending", "success", "failure", "cancelled"}
    /\ r.rows \in [Keys -> Rows]
    /\ \A set \in {r.seen, r.concurrent, r.removed, r.protectedAtPrune, r.displayed} :
          set \subseteq Keys

PruneOnlyAfterSuccessfulComplete == r.removed # {} => r.result = "success" /\ r.seen = Visible
PruneOnlyEligibleUnseen == r.removed \subseteq Eligibility \ r.seen
KeepNewerRevisions ==
    /\ r.removed \cap (r.protectedAtPrune \cup r.concurrent) = {}
    /\ \A k \in r.seen \cup r.concurrent : r.rows[k] = "new"
IgnoredAndOutsideRetained == \A k \in Keys \ Eligibility : r.rows[k] # "absent"
AllIgnoredDoesNotPrune == r.scenario = "all-ignored" => r.removed = {} /\ r.result # "success"
EmptyCanOnlyPruneOld == r.scenario = "empty" /\ r.result = "success" =>
    \A k \in Eligibility : r.rows[k] # "old"

DisplayReadsOnlyLocal == [][r.displayed' # r.displayed => r.displayed' = IndexKeys]_r
=============================================================================
