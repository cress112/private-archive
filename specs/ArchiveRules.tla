----------------------------- MODULE ArchiveRules ------------------------------
EXTENDS ArchiveDomain, FiniteSets, Sequences

\* Rules outside archive-domain. A relative depth of 0 denotes the root;
\* relation to that root is resolved before passing candidates to this module.
InDepth(relativeDepth, recursive, maximum) ==
    IF recursive
    THEN relativeDepth >= 1 /\ (~maximum.present \/ relativeDepth <= maximum.value)
    ELSE relativeDepth = 0

Selected(scoped, ignoredAtSource, ignoredAtDestination) ==
    scoped \ (ignoredAtSource \cup ignoredAtDestination)

\* Each sequence is already in key order for one requested URI.
RECURSIVE JoinTargets(_), KeepFirst(_, _)
JoinTargets(groups) ==
    IF groups = <<>> THEN <<>> ELSE Head(groups) \o JoinTargets(Tail(groups))

KeepFirst(items, seen) ==
    IF items = <<>> THEN <<>>
    ELSE IF Head(items) \in seen THEN KeepFirst(Tail(items), seen)
         ELSE <<Head(items)>> \o KeepFirst(Tail(items), seen \cup {Head(items)})

RestorePlan(groups) == KeepFirst(JoinTargets(groups), {})

MoveStoreAllowed(src, dst) ==
    /\ src.scheme.tag = "s3"
    /\ dst.scheme = src.scheme
    /\ dst.namespace = src.namespace

Effective(builtIn, saved, runtime) ==
    IF runtime.present THEN runtime.value
    ELSE IF saved.present THEN saved.value ELSE builtIn

CopyJobsDefault == 2
PreflightJobsDefault == 8
S3WriteJobsDefault == 4
GuiJobsDefault == 2

CopyJobsRange == Parallelism(10)
PreflightJobsRange == Parallelism(32)
S3WriteJobsRange == Parallelism(10)
GuiJobsRange == Parallelism(4)
FileWindow(overlap, limit) == IF overlap THEN 1 ELSE limit
PreflightWindow(overlap, limit) == IF overlap THEN 1 ELSE limit

Evidence == {"equal", "different", "unknown"}
TimeEvidence(left, right) ==
    IF ~(left.present /\ right.present) THEN "unknown"
    ELSE IF left.value = right.value THEN "equal" ELSE "different"

\* A local digest, if obtainable, has the algorithm requested by remote HEAD.
ChecksumEvidence(left, right) ==
    IF ~(left.present /\ right.present) THEN "unknown"
    ELSE IF left.value.scope # "full-object" \/ right.value.scope # "full-object"
            \/ left.value.algorithm # right.value.algorithm
         THEN "unknown"
         ELSE IF left.value.value = right.value.value THEN "equal" ELSE "different"

BothEvidence(left, right) ==
    IF "different" \in {left, right} THEN "different"
    ELSE IF "unknown" \in {left, right} THEN "unknown" ELSE "equal"

MatchEvidence(criterion, mtime, checksum) ==
    CASE criterion = "mtime" -> mtime
      [] criterion = "checksum" -> checksum
      [] OTHER -> BothEvidence(mtime, checksum)

Disposition(policy, facts) ==
    IF Unconditional(policy) \/ ~facts.exists \/ ~facts.sameSize THEN [action |-> "overwrite", reason |-> "new-or-different"]
    ELSE LET evidence == MatchEvidence(policy.criterion, facts.mtime, facts.checksum)
         IN CASE evidence = "different" -> [action |-> "overwrite", reason |-> "new-or-different"]
               [] evidence = "equal" -> [action |-> policy.onSame, reason |-> "same"]
               [] OTHER -> [action |-> policy.onUnknown, reason |-> "unknown"]

CopySourceBlocked(restoreTag) == restoreTag \in {"archived", "restoring"}

RestoreEligibility(tier, status) ==
    IF tier = "immediate" \/ status \in {"not-required", "restoring", "restored"}
    THEN "ineligible"
    ELSE IF tier = "cold" /\ status = "archived" THEN "eligible" ELSE "unknown"

CliExit(result) ==
    CASE result = "success" -> 0
      [] result = "input" -> 2
      [] result = "cancelled" -> 130
      [] OTHER -> 1

\* GUI uses an observation from the local index. Time is an input.
RowStorage(entryKind, scheme, class) ==
    IF entryKind # "object" THEN "virtual"
    ELSE IF scheme # "s3" \/ ~class.present THEN "unclassified"
    ELSE CASE class.value = "standard" -> "s3-standard"
           [] class.value = "archived" -> "s3-archived"
           [] OTHER -> "unclassified"

RowAvailability(entryKind, scheme, storage, status, until, now) ==
    IF entryKind # "object" THEN "not-applicable"
    ELSE IF scheme # "s3" THEN "unknown"
    ELSE IF storage = "s3-standard" THEN "ready"
    ELSE CASE status = "not-required" /\ storage # "s3-archived" -> "ready"
           [] status = "restoring" -> "restoring"
           [] status = "archived" -> "needs-restore"
           [] status = "restored" ->
                  IF until.present /\ until.value <= now THEN "needs-restore" ELSE "ready"
           [] OTHER -> "unknown"

BoldFilename(availability) == availability = "ready"

\* Rows contain sizes from all matched descendants. A missing size fails.
RECURSIVE SumBytes(_)
SumBytes(sizes) == IF sizes = <<>> THEN 0 ELSE Head(sizes).value + SumBytes(Tail(sizes))
FolderSize(pending, sizes) ==
    IF pending THEN [status |-> "calculating", bytes |-> 0]
    ELSE IF \E i \in 1..Len(sizes) : ~sizes[i].present
         THEN [status |-> "failed", bytes |-> 0]
         ELSE [status |-> "ready", bytes |-> SumBytes(sizes)]

DotPositions(name) == {i \in 1..Len(name) : name[i] = "."}
Latest(numbers) == CHOOSE n \in numbers : \A other \in numbers : other <= n
IsTar(s) ==
    IF Len(s) = 3
    THEN s[1] \in {"t", "T"} /\ s[2] \in {"a", "A"} /\ s[3] \in {"r", "R"}
    ELSE FALSE
IsGz(s) ==
    IF Len(s) = 2 THEN s[1] \in {"g", "G"} /\ s[2] \in {"z", "Z"} ELSE FALSE

\* Filenames and the resulting sort keys are sequences of characters.
ExtensionKey(name, object) ==
    LET dots == DotPositions(name)
    IN IF ~object \/ dots = {} THEN <<>>
       ELSE LET last == Latest(dots)
                prev == IF dots = {last} THEN 0 ELSE Latest(dots \ {last})
                ext == SubSeq(name, last + 1, Len(name))
                component == SubSeq(name, prev + 1, last - 1)
            IN IF last = 1 THEN <<>>
               ELSE IF IsGz(ext) /\ IsTar(component)
                    THEN SubSeq(name, prev + 1, Len(name)) ELSE ext

\* Ranks preserve the ordering of the corresponding bytes or numeric size.
\* Missing values are always last and tied terms fall back to URI ascending.
RankOrder(left, right, descending) ==
    CASE ~left.present /\ ~right.present -> "tie"
      [] ~left.present -> "after"
      [] ~right.present -> "before"
      [] left.value = right.value -> "tie"
      [] (left.value < right.value) # descending -> "before"
      [] OTHER -> "after"

RECURSIVE SortOrder(_, _, _, _, _)
SortOrder(left, right, directions, leftUri, rightUri) ==
    IF directions = <<>> THEN RankOrder(Some(leftUri), Some(rightUri), FALSE)
    ELSE LET order == RankOrder(Head(left), Head(right), Head(directions))
         IN IF order = "tie"
            THEN SortOrder(Tail(left), Tail(right), Tail(directions), leftUri, rightUri)
            ELSE order

\* SDK call numbers are monotone start identifiers. The calls carry API/URI.
RemoteLine(finished, calls, active) ==
    IF finished \/ Len(calls) = 0 THEN [tag |-> "hidden", call |-> 0]
    ELSE IF active = {} THEN [tag |-> "recent", call |-> Len(calls)]
         ELSE [tag |-> "active", call |-> Latest(active)]

\* Pending confirmations occupy GUI slots. No object-range lock is imposed here.
CanStartGuiJob(active, limit) == active < limit

\* Count additional per-file attempts across preflight and transfer.
CanRetry(retryable, used, limit) == retryable /\ used < limit
RetryDelaySeconds(used) == 2 ^ used
=============================================================================
