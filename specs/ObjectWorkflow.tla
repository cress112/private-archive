---------------------------- MODULE ObjectWorkflow ------------------------------
EXTENDS ArchiveRules

VARIABLE o

Files == 1..2
Kinds == {"rm", "restore"}
Modes == {"cli-terminal", "cli-nonterminal", "gui"}
Scenarios == {"normal", "empty", "all-ignored", "protected", "late-scan-error", "restore-rejected"}

\* This list is the deduplicated manifest order. For restore it has already
\* incorporated input URI order, key order and repeated observations.
Targets ==
    IF o.scenario \in {"empty", "all-ignored"} THEN <<>>
    ELSE IF o.kind = "restore" THEN RestorePlan(<< <<1, 2>>, <<2>> >>) ELSE <<1, 2>>
AutoAllowed == o.auto /\ o.mode # "gui"
NonInteractiveRemoval == o.kind = "rm" /\ o.mode = "cli-nonterminal" /\ ~AutoAllowed

Init ==
    \E kind \in Kinds, mode \in Modes, auto \in BOOLEAN, scenario \in Scenarios :
      /\ kind = "restore" => ~auto
      /\ mode = "gui" => ~auto
      /\ o = [kind |-> kind, mode |-> mode, auto |-> auto, scenario |-> scenario,
                pc |-> "start", scanned |-> 0, sealed |-> FALSE,
                approved |-> FALSE, confirmations |-> 0,
                issued |-> 0, inFlight |-> 0, reported |-> {},
                unknown |-> {}, result |-> "pending"]

Start ==
    /\ o.pc = "start"
    /\ o' = IF NonInteractiveRemoval
             THEN [o EXCEPT !.pc = "end", !.result = "input"]
             ELSE [o EXCEPT !.pc = "scan"]

Observe ==
    /\ o.pc = "scan"
    /\ o.scanned < Len(Targets)
    /\ o' = [o EXCEPT !.scanned = @ + 1]

Seal ==
    /\ o.pc = "scan"
    /\ Len(Targets) = o.scanned
    /\ CASE o.scenario = "protected" ->
               o' = [o EXCEPT !.pc = "end", !.result = "input"]
          [] o.scenario \in {"empty", "all-ignored", "late-scan-error"}
             \/ (o.kind = "restore" /\ o.scenario = "restore-rejected") ->
               o' = [o EXCEPT !.pc = "end", !.result = "failure"]
          [] OTHER ->
               o' = [o EXCEPT !.sealed = TRUE,
                              !.pc = IF o.kind = "rm" /\ ~AutoAllowed THEN "confirm" ELSE "run"]

Approve(yes) ==
    /\ o.pc = "confirm"
    /\ o' = [o EXCEPT !.confirmations = @ + 1, !.approved = yes,
                     !.pc = IF yes THEN "run" ELSE "end",
                     !.result = IF yes THEN @ ELSE "failure"]

Issue ==
    /\ o.pc = "run"
    /\ o.inFlight = 0
    /\ o.issued < Len(Targets)
    /\ o' = [o EXCEPT !.issued = @ + 1, !.inFlight = Targets[o.issued + 1]]

\* A 200 response to a restore after its state changed is not new acceptance.
Resolve(response) ==
    /\ o.inFlight # 0
    /\ response = "already-ready" => o.kind = "restore"
    /\ o' = [o EXCEPT !.inFlight = 0,
                     !.reported = IF response = "confirmed" THEN @ \cup {o.inFlight} ELSE @,
                     !.unknown = IF response = "unknown" THEN @ \cup {o.inFlight} ELSE @,
                     !.pc = IF o.pc = "drain" \/ response # "confirmed" THEN "end" ELSE @,
                     !.result = IF o.result # "pending" \/ response = "confirmed" THEN @
                                ELSE IF response = "unknown" THEN "unknown" ELSE "failure"]

EndSuccess ==
    /\ o.pc = "run"
    /\ o.inFlight = 0
    /\ o.issued = Len(Targets)
    /\ o' = [o EXCEPT !.pc = "end", !.result = "success"]

Cancel ==
    /\ o.pc \in {"start", "scan", "confirm", "run"}
    /\ o' = [o EXCEPT !.pc = IF o.inFlight = 0 THEN "end" ELSE "drain",
                     !.result = "cancelled"]

Next ==
    \/ Start \/ Observe \/ Seal \/ EndSuccess \/ Issue \/ Cancel
    \/ \E yes \in BOOLEAN : Approve(yes)
    \/ \E response \in {"confirmed", "unknown", "error", "already-ready"} : Resolve(response)

Spec == Init /\ [][Next]_o

TypeOK ==
    /\ o.kind \in Kinds
    /\ o.mode \in Modes
    /\ o.scenario \in Scenarios
    /\ o.pc \in {"start", "scan", "confirm", "run", "drain", "end"}
    /\ o.result \in {"pending", "success", "failure", "input", "unknown", "cancelled"}
    /\ o.issued \in 0..Len(Targets)
    /\ o.scanned \in 0..Len(Targets)
    /\ o.inFlight \in ({0} \cup Files)
    /\ o.confirmations \in 0..1
    /\ o.reported \subseteq Files
    /\ o.unknown \subseteq Files

RequiresPreflightAndConsent ==
    o.issued > 0 =>
      /\ o.sealed
      /\ Len(Targets) = o.scanned
      /\ o.kind = "restore" \/ o.approved \/ AutoAllowed
      /\ o.kind = "restore" \/ o.mode # "gui" \/ o.confirmations = 1

NonTerminalRejectedBeforeScan == NonInteractiveRemoval => o.scanned = 0
RejectionsIssueNothing ==
    (o.scenario \in {"empty", "all-ignored", "protected", "late-scan-error"}
      \/ (o.kind = "restore" /\ o.scenario = "restore-rejected")) => o.issued = 0
NoUnknownReceipt == o.reported \cap o.unknown = {}
ConfirmedIsIssued ==
    (o.reported \cup o.unknown) \subseteq {Targets[i] : i \in 1..o.issued}
SuccessConfirmsEveryTarget == o.result = "success" => Cardinality(o.reported) = Len(Targets)
NoNewRequestAfterStop == [][o.pc \in {"drain", "end"} => o.issued' = o.issued]_o
=============================================================================
