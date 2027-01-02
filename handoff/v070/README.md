# v0.7.0 Wave 2 handoff

Temporary. Delete `handoff/` before this branch is merged.

`v0.7.0-wave2` is `v0.7.0-dev` at `40a825f` (878 Blood tests and 202 Rust tests passed there) with the branches of
Wave 2 Agents 10 to 14 merged. Each agent owned separate files, so the merges had no conflicts. What they needed in files
they did not own is in the patches here, **which are not applied yet**. Until they are, some new features are off
(for example `TYPES_WIRED` in `types.blood`) and some code has no caller.

| Patch | Issues | State when the agents were stopped |
|---|---|---|
| `a10.patch` | #25 temporal and time zones, #26 types, bytea, encodings | Branch alone: 894/894. Newest hooks: full run not finished; an earlier version passed 913/913. |
| `a11.patch` | #27 SQL, DDL, sequences, GiST KNN, ANALYZE; #34 live xmax, cmin, cmax | Final full runs of the branch and the hooks not finished. |
| `a12.patch` | #28 PL/pgSQL, triggers, overloads, partitioned ONLY and tableoid | Final full runs of the branch and the hooks not finished. |
| `a13.patch` | #29 planner and executor speed; #27 VACUUM locks, stale GiST leaves | Final full run not finished. |
| `a14.patch` | #31 WebAssembly and native size | Node 61/61, Deno 124/124, cargo 41/41 reported by the agent. |

Each patch applies to this tree alone (`git apply --3way`). Together they overlap, mostly in `sql`, `query`, `vm`, `wire`,
`ddl`, `plpgsql`, `partition11`, `storage` and `types`. `a14.patch` is a wide mechanical refactor: apply it last, and when a
hunk conflicts keep the behaviour of the other patch and redo the size change by hand.
