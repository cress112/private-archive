------------------------------- MODULE RuleChecks -------------------------------
EXTENDS ArchiveRules

VARIABLE check

Init == check = 0
Next == UNCHANGED check
Spec == Init /\ [][Next]_check

Fact(exists, sameSize, mtime, checksum) ==
    [exists |-> exists, sameSize |-> sameSize, mtime |-> mtime, checksum |-> checksum]

LocationContracts ==
    LET s3 == [tag |-> "s3", name |-> "s3"]
        other == [tag |-> "unknown", name |-> "other"]
        root == [namespace |-> "aws", scheme |-> s3, authority |-> "bucket", key |-> ""]
        leaf == [root EXCEPT !.key = "a/../%20"]
        local == [tag |-> "local", path |-> "/tmp/a", remote |-> root]
        remote == [tag |-> "remote", path |-> "", remote |-> leaf]
    IN /\ leaf \in ObjectIds({"aws"}, RemoteSchemes({"other"}), {"bucket"}, {"a/../%20"})
       /\ {local, remote} = Locations({"/tmp/a"}, {leaf}, "", root)
       /\ ~IsObject(root) /\ IsObject(leaf)
       /\ MoveStoreAllowed(leaf, [leaf EXCEPT !.authority = "bucket2"])
       /\ ~MoveStoreAllowed(leaf, [leaf EXCEPT !.scheme = other])
       /\ ~MoveStoreAllowed(leaf, [leaf EXCEPT !.namespace = "different"])

SelectionContracts ==
    /\ Selected({1, 2, 3}, {1}, {2}) = {3}
    /\ InDepth(0, FALSE, Some(1))
    /\ ~InDepth(1, FALSE, Some(1))
    /\ InDepth(1, TRUE, Some(1))
    /\ ~InDepth(2, TRUE, Some(1))
    /\ InDepth(9, TRUE, NoneOf(1))
    /\ RestoreEligibility("cold", "archived") = "eligible"
    /\ RestoreEligibility("cold", "restored") = "ineligible"
    /\ RestoreEligibility("unknown", "unknown") = "unknown"
    /\ RestorePlan(<< <<2, 3>>, <<1, 2>> >>) = <<2, 3, 1>>

EvidenceContracts ==
    LET crcA == [algorithm |-> "crc32", scope |-> "full-object", value |-> "A"]
        crcB == [crcA EXCEPT !.value = "B"]
    IN /\ ChecksumEvidence(Some(crcA), Some(crcA)) = "equal"
       /\ ChecksumEvidence(Some(crcA), Some(crcB)) = "different"
       /\ ChecksumEvidence(Some(crcA), Some([crcA EXCEPT !.scope = "composite"])) = "unknown"
       /\ ChecksumEvidence(Some(crcA), Some([crcA EXCEPT !.algorithm = "crc64-nvme"])) = "unknown"
       /\ TimeEvidence(Some(10), Some(11)) = "different"

DecisionContracts ==
    /\ \A mtime \in Evidence :
        /\ Disposition(DefaultCopyPolicy, Fact(TRUE, TRUE, mtime, "equal")).action = "skip"
        /\ Disposition(DefaultCopyPolicy, Fact(TRUE, TRUE, mtime, "different")).action = "overwrite"
        /\ Disposition(DefaultCopyPolicy, Fact(TRUE, TRUE, mtime, "unknown")).action = "ask"
    /\ \A mtime, checksum \in Evidence :
        /\ Disposition(DefaultCopyPolicy, Fact(FALSE, FALSE, mtime, checksum)).action = "overwrite"
        /\ Disposition(DefaultCopyPolicy, Fact(TRUE, FALSE, mtime, checksum)).action = "overwrite"
    /\ BothEvidence("unknown", "different") = "different"
    /\ BothEvidence("equal", "unknown") = "unknown"
    /\ BothEvidence("equal", "equal") = "equal"

SettingsAndLimits ==
    LET absent == NoneOf(0)
    IN /\ Effective(1, absent, absent) = 1
       /\ Effective(1, Some(2), absent) = 2
       /\ Effective(1, Some(2), Some(3)) = 3
       /\ CopyJobsDefault \in CopyJobsRange
       /\ PreflightJobsDefault \in PreflightJobsRange
       /\ S3WriteJobsDefault \in S3WriteJobsRange
       /\ GuiJobsDefault \in GuiJobsRange
       /\ FileWindow(TRUE, CopyJobsDefault) = 1
       /\ PreflightWindow(TRUE, PreflightJobsDefault) = 1
       /\ ~CanStartGuiJob(GuiJobsDefault, GuiJobsDefault)
       /\ ~CanRetry(TRUE, 0, 0)
       /\ CanRetry(TRUE, 1, 2) /\ ~CanRetry(TRUE, 2, 2)
       /\ RetryDelaySeconds(0) = 1 /\ RetryDelaySeconds(2) = 4

PresentationContracts ==
    LET archived == RowStorage("object", "s3", Some("archived"))
        live == <<"HEAD", "PUT">>
    IN /\ archived = "s3-archived"
       /\ BoldFilename(RowAvailability("object", "s3", archived, "restored", Some(10), 9))
       /\ ~BoldFilename(RowAvailability("object", "s3", archived, "restored", Some(10), 10))
       /\ ExtensionKey(<<".", "a">>, TRUE) = <<>>
       /\ ExtensionKey(<<"x", ".", "T", "a", "r", ".", "G", "z">>, TRUE)
               = <<"T", "a", "r", ".", "G", "z">>
       /\ FolderSize(FALSE, <<Some(3), Some(7)>>).bytes = 10
       /\ FolderSize(FALSE, <<NoneOf(0)>>).status = "failed"
       /\ SortOrder(<<NoneOf(0)>>, <<Some(1)>>, <<TRUE>>, 1, 2) = "after"
       /\ SortOrder(<<Some(3)>>, <<Some(3)>>, <<TRUE>>, 1, 2) = "before"
       /\ RemoteLine(FALSE, live, {1}).call = 1
       /\ RemoteLine(FALSE, live, {}).call = 2
       /\ RemoteLine(TRUE, live, {}).tag = "hidden"
       /\ CliExit("success") = 0 /\ CliExit("unknown") = 1
       /\ CliExit("input") = 2 /\ CliExit("cancelled") = 130
=============================================================================
