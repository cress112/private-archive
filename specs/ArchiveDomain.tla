----------------------------- MODULE ArchiveDomain -----------------------------
EXTENDS Naturals

\* archive-domain. Value sets use finite caller-supplied carriers when enumerated.
Option(values) == [present : BOOLEAN, value : values]
Some(v) == [present |-> TRUE, value |-> v]
NoneOf(v) == [present |-> FALSE, value |-> v]

RemoteSchemes(otherNames) ==
    [tag : {"s3"}, name : {"s3"}]
    \cup [tag : {"unknown"}, name : otherNames \ {"s3"}]

ObjectIds(namespaces, schemes, authorities, keys) ==
    [namespace : namespaces, scheme : schemes, authority : authorities, key : keys]

IsObject(id) == id.key # ""

\* An unused field contains a fixed placeholder of its own carrier type.
LocalLocations(paths, emptyId) == [tag : {"local"}, path : paths, remote : {emptyId}]
RemoteLocations(ids, emptyPath) == [tag : {"remote"}, path : {emptyPath}, remote : ids]
Locations(paths, ids, emptyPath, emptyId) ==
    LocalLocations(paths, emptyId) \cup RemoteLocations(ids, emptyPath)

EntryKinds == {"file", "directory", "symlink", "special"}
DataClasses == {"standard", "archived"}
StoredClasses(otherNames) ==
    [tag : DataClasses, other : {""}] \cup [tag : {"other"}, other : otherNames]

RestoreTags == {"not-required", "archived", "restoring", "restored", "unknown"}
RestoreStates(times) ==
    [tag : {"restored"}, until : Option(times)]
    \cup [tag : RestoreTags \ {"restored"}, until : [present : {FALSE}, value : times]]

ChecksumAlgorithms == {"crc32", "crc32c", "crc64-nvme", "sha1", "sha256"}
ChecksumScopes == {"full-object", "composite", "unknown"}
AlgorithmIds(otherNames) ==
    [tag : ChecksumAlgorithms, other : {""}]
    \cup [tag : {"other"}, other : otherNames]

Checksums(algorithms, digests) ==
    [algorithm : algorithms, scope : ChecksumScopes, value : digests]

ObjectMetadata(locations, sizes, checksums, times, modes, classes, tokens) ==
    [location : locations,
     kind : EntryKinds,
     size : Option(sizes),
     checksum : Option(checksums),
     originalMtime : Option(times),
     originalCreationTime : Option(times),
     unixMode : Option(modes),
     dataClass : Option(classes),
     restoreState : RestoreStates(times),
     queriedAt : Option(times),
     storeModified : Option(times),
     versionToken : Option(tokens)]

CopyMatches == {"checksum", "mtime", "mtime-and-checksum"}
CopyActions == {"overwrite", "skip", "ask"}
CopyPolicies == [criterion : CopyMatches, onSame : CopyActions, onUnknown : CopyActions]
DefaultCopyPolicy == [criterion |-> "checksum", onSame |-> "skip", onUnknown |-> "ask"]
Unconditional(policy) == policy.onSame = "overwrite" /\ policy.onUnknown = "overwrite"

Parallelism(maximum) == 1..maximum
ValidParallelDefault(default, maximum) == default \in Parallelism(maximum)

RestoreTiers == {"Bulk", "Standard"}
LogLevels == <<"error", "warn", "info", "debug", "trace">>
AllowsLog(maximum, severity) ==
    \E i, j \in 1..5 : LogLevels[i] = severity /\ LogLevels[j] = maximum /\ i <= j

ErrorKinds ==
    {"input", "not-found", "permission", "unavailable", "integrity",
     "io", "cancelled", "unsupported"}
OperationOutcomes == {"not-started", "failed", "unknown"}
ErrorContexts(texts, causeLists) ==
    [sourceUri : Option(texts), destinationUri : Option(texts), requestId : Option(texts),
     causes : causeLists, retryable : BOOLEAN]
OperationErrors(texts, causeLists) ==
    [kind : ErrorKinds, stage : texts, code : Option(texts), message : texts,
     outcome : OperationOutcomes, context : ErrorContexts(texts, causeLists)]
WarningCategories == {"conflict", "index", "attributes", "verification", "cleanup", "ignored"}
Warnings(texts) == [category : WarningCategories, stage : texts, uri : texts,
                    code : Option(texts), message : texts]
=============================================================================
