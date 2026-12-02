--------------------------- MODULE LocalReplaceRace -----------------------------
EXTENDS Naturals

\* Existing local file: stat and rename are separate filesystem operations.
\* Revisions 1, 2, 3 stand for the observed file, another writer, and this copy.
VARIABLE l

Init == l = [file |-> 1, phase |-> "check", atReplace |-> 0]

Check ==
    /\ l.phase = "check"
    /\ l' = [l EXCEPT !.phase = IF l.file = 1 THEN "replace" ELSE "conflict"]

OtherWrite ==
    /\ l.phase \in {"check", "replace"}
    /\ l.file = 1
    /\ l' = [l EXCEPT !.file = 2]

Replace ==
    /\ l.phase = "replace"
    /\ l' = [l EXCEPT !.file = 3, !.phase = "done", !.atReplace = l.file]

Next == Check \/ OtherWrite \/ Replace
Spec == Init /\ [][Next]_l

TypeOK ==
    /\ l.phase \in {"check", "replace", "conflict", "done"}
    /\ l.file \in 1..3
    /\ l.atReplace \in 0..2

DetectedConflictStopsReplace == l.phase = "conflict" => l.file = 2 /\ l.atReplace = 0

\* This stronger property is intentionally separate: Check, OtherWrite,
\* Replace should produce a counterexample on the current implementation.
NoConcurrentOverwrite == l.phase = "done" => l.atReplace = 1
=============================================================================
