----------------------------- MODULE MoveWorkflow -------------------------------
EXTENDS ArchiveRules

VARIABLE m

Files == 1..2
MoveInputs == {"ready", "empty", "destination-exists", "archived-source",
               "different-store", "overlap", "protected"}

Init ==
    \E scenario \in MoveInputs :
      m = [pc |-> "preflight", scenario |-> scenario,
           destination |-> IF scenario = "destination-exists" THEN {2} ELSE {},
           srcChanged |-> {}, copied |-> {}, removed |-> {},
           unknownCopy |-> {}, unknownDelete |-> {}, result |-> "pending"]

Preflight ==
    /\ m.pc = "preflight"
    /\ IF m.scenario = "ready"
       THEN m' = [m EXCEPT !.pc = "copy"]
       ELSE m' = [m EXCEPT !.pc = "end",
                           !.result = IF m.scenario \in {"different-store", "overlap", "protected"}
                                      THEN "input" ELSE "failure"]

\* Revisions stand for ETags. Other actors may change a source or create a
\* destination between preflight and a conditional store operation.
ChangeSource(f) ==
    /\ m.pc \in {"copy", "delete"}
    /\ f \notin (m.srcChanged \cup m.removed)
    /\ m' = [m EXCEPT !.srcChanged = @ \cup {f}]

CreateDestination(f) ==
    /\ m.pc = "copy"
    /\ f \notin m.destination
    /\ m' = [m EXCEPT !.destination = @ \cup {f}]

CopyNext(f) == m.pc = "copy" /\ f = Cardinality(m.copied) + 1
CopyCondition(f) == f \notin (m.destination \cup m.srcChanged)

CopyVerified(f) ==
    /\ CopyNext(f)
    /\ CopyCondition(f)
    /\ m' = [m EXCEPT !.destination = @ \cup {f}, !.copied = @ \cup {f}]

CopyFailed(f, unknown, wrote) ==
    /\ CopyNext(f)
    /\ wrote => unknown /\ CopyCondition(f)
    /\ m' = [m EXCEPT !.pc = "end", !.result = IF unknown THEN "unknown" ELSE "failure",
                       !.unknownCopy = IF unknown THEN {f} ELSE {},
                       !.destination = IF wrote THEN @ \cup {f} ELSE @]

CopyBarrier ==
    /\ m.pc = "copy"
    /\ m.copied = Files
    /\ m' = [m EXCEPT !.pc = "delete"]

DeleteNext(f) == m.pc = "delete" /\ f = Cardinality(m.removed) + 1

DeleteConfirmed(f) ==
    /\ DeleteNext(f)
    /\ f \notin m.srcChanged
    /\ m' = [m EXCEPT !.removed = @ \cup {f}]

DeleteFailed(f, unknown) ==
    /\ DeleteNext(f)
    /\ m' = [m EXCEPT !.pc = "end", !.result = IF unknown THEN "unknown" ELSE "failure",
                       !.unknownDelete = IF unknown THEN {f} ELSE {}]

Finish ==
    /\ m.pc = "delete"
    /\ m.removed = Files
    /\ m' = [m EXCEPT !.pc = "end", !.result = "success"]

Cancel ==
    /\ m.pc # "end"
    /\ m' = [m EXCEPT !.pc = "end", !.result = "cancelled"]

Next ==
    \/ Preflight \/ CopyBarrier \/ Finish \/ Cancel
    \/ \E f \in Files :
         \/ ChangeSource(f) \/ CreateDestination(f)
         \/ CopyVerified(f) \/ DeleteConfirmed(f)
         \/ \E unknown, wrote \in BOOLEAN : CopyFailed(f, unknown, wrote)
         \/ \E unknown \in BOOLEAN : DeleteFailed(f, unknown)

Spec == Init /\ [][Next]_m

TypeOK ==
    /\ m.pc \in {"preflight", "copy", "delete", "end"}
    /\ m.scenario \in MoveInputs
    /\ m.result \in {"pending", "success", "failure", "input", "unknown", "cancelled"}
    /\ \A set \in {m.destination, m.srcChanged, m.copied, m.removed, m.unknownCopy, m.unknownDelete} :
          set \subseteq Files

NoMutationOnPreflightFailure ==
    m.scenario # "ready" => m.copied = {} /\ m.removed = {} /\ m.unknownCopy = {} /\ m.unknownDelete = {}
DeleteRequiresAllCopies ==
    (m.removed \cup m.unknownDelete) # {} => m.copied = Files
NoDeleteOfChangedSource == m.removed \cap m.srcChanged = {}
VerifiedCopiesExist == m.copied \subseteq m.destination
NoUnknownReceipt == m.copied \cap m.unknownCopy = {} /\ m.removed \cap m.unknownDelete = {}
ProgressIsConfirmedDeletion == Cardinality(m.removed) <= Cardinality(m.copied)
SuccessRequiresAllDeleted == m.result = "success" => m.removed = Files
ReceiptsPersist == [][m.copied \subseteq m.copied' /\ m.removed \subseteq m.removed']_m
=============================================================================
