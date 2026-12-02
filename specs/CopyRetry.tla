------------------------------- MODULE CopyRetry -------------------------------
EXTENDS ArchiveRules

CONSTANT RetryLimit
ASSUME RetryLimit \in Nat

VARIABLE a

Init ==
    a = [phase |-> "probe", resume |-> "probe",
         probeRetries |-> 0, transferRetries |-> 0, unknownSeen |-> FALSE,
         result |-> "pending"]

Used == a.probeRetries + a.transferRetries

ProbeSucceeded ==
    /\ a.phase = "probe"
    /\ a' = [a EXCEPT !.phase = "transfer", !.resume = "transfer"]

TransferSucceeded ==
    /\ a.phase = "transfer"
    /\ a' = [a EXCEPT !.phase = "end", !.result = "success"]

Fail(kind) ==
    /\ a.phase \in {"probe", "transfer"}
    /\ kind \in {"unknown", "unknown-final"} => a.phase = "transfer"
    /\ LET retryable == kind \in {"transient", "unknown"}
           unknown == a.unknownSeen \/ kind \in {"unknown", "unknown-final"}
       IN IF CanRetry(retryable, Used, RetryLimit)
          THEN a' = [a EXCEPT !.phase = "wait", !.resume = a.phase, !.unknownSeen = unknown]
          ELSE a' = [a EXCEPT !.phase = "end", !.unknownSeen = unknown,
                              !.result = IF unknown THEN "unknown" ELSE "failure"]

\* Waiting abstracts the delay and a new transfer starts from byte zero.
Retry ==
    /\ a.phase = "wait"
    /\ a' = [a EXCEPT !.phase = a.resume,
                     !.probeRetries = IF a.resume = "probe" THEN @ + 1 ELSE @,
                     !.transferRetries = IF a.resume = "transfer" THEN @ + 1 ELSE @]

Cancel ==
    /\ a.phase # "end"
    /\ a' = [a EXCEPT !.phase = "end", !.result = "cancelled"]

Next ==
    \/ ProbeSucceeded \/ TransferSucceeded \/ Retry \/ Cancel
    \/ \E kind \in {"transient", "unknown", "unknown-final", "permanent"} : Fail(kind)

Spec == Init /\ [][Next]_a

TypeOK ==
    /\ a.phase \in {"probe", "transfer", "wait", "end"}
    /\ a.resume \in {"probe", "transfer"}
    /\ a.result \in {"pending", "success", "failure", "unknown", "cancelled"}
    /\ a.unknownSeen \in BOOLEAN
    /\ a.probeRetries \in 0..RetryLimit
    /\ a.transferRetries \in 0..RetryLimit

SharedBudget == Used <= RetryLimit
NeverWaitWithoutBudget == a.phase = "wait" => Used < RetryLimit
KeepUnknownOnLaterFailure == a.unknownSeen => a.result # "failure"
NoRestartAfterStop == [][a.phase = "end" => a' = a]_a
=============================================================================
