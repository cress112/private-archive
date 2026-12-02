---------------------------- MODULE CopyWorkflow -------------------------------
EXTENDS ArchiveRules

CONSTANTS Jobs, Probes, Writes
ASSUME /\ Jobs \in CopyJobsRange
       /\ Probes \in PreflightJobsRange
       /\ Writes \in S3WriteJobsRange

VARIABLE s

Files == 1..2
Outcomes == {"pending", "success", "failure", "input", "unknown", "cancelled"}

Observation(exists, sameSize, mtime, checksum, blocked, ignored, protected) ==
    [exists |-> exists, sameSize |-> sameSize, mtime |-> mtime, checksum |-> checksum,
     blocked |-> blocked, ignored |-> ignored, protected |-> protected]

New == Observation(FALSE, FALSE, "unknown", "unknown", FALSE, FALSE, FALSE)
Same == Observation(TRUE, TRUE, "equal", "equal", FALSE, FALSE, FALSE)
Different == [Same EXCEPT !.checksum = "different"]
Unknown == [Same EXCEPT !.checksum = "unknown"]
ColdSame == [Same EXCEPT !.blocked = TRUE]
Ignored == [New EXCEPT !.ignored = TRUE]
Protected == [New EXCEPT !.protected = TRUE]
IgnoredProtected == [Protected EXCEPT !.ignored = TRUE]

Inputs ==
    {<<Same, New>>, <<Same, Same>>, <<Different, Unknown>>, <<ColdSame, Unknown>>,
     <<Ignored, Ignored>>, <<Protected, New>>, <<IgnoredProtected, New>>, <<Different, ColdSame>>}

Policies ==
    {DefaultCopyPolicy,
     [DefaultCopyPolicy EXCEPT !.onSame = "ask"],
     [DefaultCopyPolicy EXCEPT !.onUnknown = "skip"],
     [DefaultCopyPolicy EXCEPT !.criterion = "mtime-and-checksum"],
     [DefaultCopyPolicy EXCEPT !.onSame = "overwrite", !.onUnknown = "overwrite"]}

Init ==
    \E input \in Inputs, policy \in Policies, interactive, overlap \in BOOLEAN :
      s = [pc |-> "probe", input |-> input, policy |-> policy, interactive |-> interactive,
           overlap |-> overlap, probing |-> {}, seen |-> {}, answer |-> "unanswered",
           active |-> {}, writing |-> {}, started |-> {}, atStop |-> {},
           changed |-> {}, safeCommits |-> {}, committed |-> {}, reported |-> {},
           uncertain |-> {}, result |-> "pending"]

Targets == {f \in Files : ~s.input[f].ignored}
Waiting == {f \in Targets : Disposition(s.policy, s.input[f]).action = "ask"}
Transfers ==
    {f \in Targets : Disposition(s.policy, s.input[f]).action = "overwrite"}
    \cup (IF s.answer = "overwrite" THEN Waiting ELSE {})

StartProbe(f) ==
    /\ s.pc = "probe"
    /\ f \notin (s.seen \cup s.probing)
    /\ Cardinality(s.probing) < PreflightWindow(s.overlap, Probes)
    /\ s' = [s EXCEPT !.probing = @ \cup {f}]

FinishProbe(f) ==
    /\ s.pc = "probe"
    /\ f \in s.probing
    /\ s' = [s EXCEPT !.probing = @ \ {f}, !.seen = @ \cup {f}]

PreflightFailure ==
    /\ s.pc = "probe"
    /\ s' = [s EXCEPT !.pc = "end", !.probing = {}, !.result = "failure"]

Seal ==
    /\ s.pc = "probe"
    /\ s.seen = Files
    /\ IF \E f \in Targets : s.input[f].protected
       THEN s' = [s EXCEPT !.pc = "end", !.result = "input"]
       ELSE IF Targets = {}
            THEN s' = [s EXCEPT !.pc = "end", !.result = "failure"]
            ELSE s' = [s EXCEPT !.pc = IF Waiting = {} THEN "validate" ELSE "confirm"]

Decide(answer) ==
    /\ s.pc = "confirm"
    /\ s.interactive
    /\ s' = [s EXCEPT !.pc = "validate", !.answer = answer]

NoConfirmation ==
    /\ s.pc = "confirm"
    /\ s' = [s EXCEPT !.pc = "end", !.result = "failure"]

Validate ==
    /\ s.pc = "validate"
    /\ IF \E f \in Transfers : s.input[f].blocked
       THEN s' = [s EXCEPT !.pc = "end", !.result = "failure"]
       ELSE s' = [s EXCEPT !.pc = "transfer"]

StartFile(f) ==
    /\ s.pc = "transfer"
    /\ f \in Transfers \ s.started
    /\ Cardinality(s.active) < FileWindow(s.overlap, Jobs)
    /\ s' = [s EXCEPT !.active = @ \cup {f}, !.started = @ \cup {f}]

StartWrite(f) ==
    /\ s.pc = "transfer"
    /\ f \in s.active \ s.writing
    /\ Cardinality(s.writing) < Writes
    /\ s' = [s EXCEPT !.writing = @ \cup {f}]

\* One external revision change per destination. This is independent of cp.
ChangeDestination(f) ==
    /\ s.pc \in {"confirm", "validate", "transfer", "drain"}
    /\ f \notin s.changed
    /\ s' = [s EXCEPT !.changed = @ \cup {f}]

MayCommit(f) == Unconditional(s.policy) \/ f \notin s.changed

SettleKnown(f) ==
    /\ f \in s.writing
    /\ MayCommit(f)
    /\ s' = [s EXCEPT !.writing = @ \ {f}, !.active = @ \ {f},
                     !.safeCommits = IF f \notin s.changed THEN @ \cup {f} ELSE @,
                     !.committed = @ \cup {f}, !.reported = @ \cup {f}]

\* A lost reply allows a real write, but it supplies no success receipt.
SettleBad(f, reason, didWrite) ==
    /\ f \in s.writing
    /\ IF reason = "unknown" THEN ~didWrite \/ MayCommit(f)
       ELSE ~didWrite /\ ~MayCommit(f)
    /\ s' = [s EXCEPT !.pc = "drain", !.result = IF @ = "pending" THEN reason ELSE @,
                     !.atStop = s.started, !.writing = @ \ {f}, !.active = s.writing \ {f},
                     !.uncertain = IF reason = "unknown" THEN @ \cup {f} ELSE @,
                     !.committed = IF didWrite THEN @ \cup {f} ELSE @,
                     !.safeCommits = IF didWrite /\ f \notin s.changed THEN @ \cup {f} ELSE @]

Cancel ==
    /\ s.pc \in {"probe", "confirm", "validate", "transfer"}
    /\ s' = [s EXCEPT !.pc = "drain", !.result = "cancelled", !.probing = {},
                     !.atStop = s.started, !.active = s.writing]

Finish ==
    \/ /\ s.pc = "transfer"
       /\ s.reported = Transfers
       /\ s' = [s EXCEPT !.pc = "end", !.result = "success"]
    \/ /\ s.pc = "drain"
       /\ s.writing = {}
       /\ s' = [s EXCEPT !.pc = "end"]

Next ==
    \/ \E f \in Files :
         \/ StartProbe(f) \/ FinishProbe(f)
         \/ StartFile(f) \/ StartWrite(f) \/ ChangeDestination(f) \/ SettleKnown(f)
         \/ SettleBad(f, "failure", FALSE)
         \/ \E didWrite \in BOOLEAN : SettleBad(f, "unknown", didWrite)
    \/ \E answer \in {"skip", "overwrite"} : Decide(answer)
    \/ PreflightFailure \/ Seal \/ NoConfirmation \/ Validate \/ Cancel \/ Finish

Spec == Init /\ [][Next]_s

TypeOK ==
    /\ s.pc \in {"probe", "confirm", "validate", "transfer", "drain", "end"}
    /\ s.input \in Inputs
    /\ s.policy \in CopyPolicies
    /\ s.interactive \in BOOLEAN
    /\ s.overlap \in BOOLEAN
    /\ s.answer \in {"unanswered", "skip", "overwrite"}
    /\ s.result \in Outcomes
    /\ \A set \in {s.probing, s.seen, s.active, s.writing, s.started, s.atStop,
                     s.changed, s.safeCommits, s.committed, s.reported, s.uncertain} :
          set \subseteq Files

TransferAfterPreflight ==
    /\ s.started \subseteq Transfers
    /\ s.started # {} =>
           /\ s.seen = Files
           /\ Waiting = {} \/ s.answer # "unanswered"
           /\ \A f \in Targets : ~s.input[f].protected
           /\ \A f \in Transfers : ~s.input[f].blocked

Bounds ==
    /\ Cardinality(s.probing) <= PreflightWindow(s.overlap, Probes)
    /\ Cardinality(s.active) <= FileWindow(s.overlap, Jobs)
    /\ Cardinality(s.writing) <= Writes
    /\ s.writing \subseteq s.active

ReportsHaveEvidence ==
    /\ s.reported \subseteq s.committed
    /\ s.reported \cap s.uncertain = {}
    /\ s.committed \subseteq s.started
    /\ ~Unconditional(s.policy) => s.safeCommits = s.committed

NoStartAfterStop == s.pc = "drain" => s.started = s.atStop
NoWriteWithoutAnswer == ~s.interactive /\ Waiting # {} => s.committed = {}
SuccessCoversTransfers ==
    s.result = "success" => Targets # {} /\ s.reported = Transfers

ReportsPersist == [][s.reported \subseteq s.reported']_s
=============================================================================
