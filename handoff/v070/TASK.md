# Task

Finish the v0.7.0 Wave 2 integration of Bloodgres on the branch v0.7.0-wave2. All the work happens in this cloud machine.

Start:
1. Check that you are on the code of origin/v0.7.0-wave2 (it has the folder handoff/v070). If not, fetch it and work from it.
2. Run ./scripts/cloud-setup.sh. It installs the Blood compiler, Rust and the PostgreSQL 18 image. It has not been tried in a cloud session before, so fix it if it fails. Do not go on without the image pgvector/pgvector:pg18: without it the PostgreSQL 18 tests pass without testing anything. If you cannot get it, say so plainly and report no PostgreSQL 18 result as passed.
3. Read AGENT.md, handoff/v070/README.md and the GitHub issues #25, #26, #27, #28, #29, #31 and #34.

Then:
4. Apply the patches in handoff/v070 one at a time in this order: a10, a11, a12, a13, a14. Use git apply --3way, resolve overlaps so that the behaviour of every patch is kept, run `blood check --all-errors .` after each, commit and push after each one. Push often: unpushed work is lost if this machine is reclaimed.
5. Run the full gate and fix what fails: `blood test .` in blood/, ./scripts/build-native.sh, the Rust release suite with --test-threads=1 including the live PostgreSQL 18 tests, clippy, the WebAssembly build with the Node and Deno tests, and ./scripts/test-connectors.sh as far as the tools here allow. Never weaken or delete a test to make it pass. Where expected results are in doubt, PostgreSQL 18 decides.
6. Go through the checklists of those seven issues and finish what is still missing.
7. Bump all packages, crates and connectors to 0.7.0 and update README.md, ROADMAP.md, docs/ and site/src as AGENT.md says (`node site/build.mjs --check` must report no errors). Only publish numbers you measured. Do not publish new speed comparisons with PostgreSQL from this shared machine.
8. Delete handoff/, and open a pull request from your branch to main. In its description list for each issue what is done and what is not, with the real test counts. Watch CI and fix failures.

Limits: do not merge the pull request, do not push tags, do not publish a release and do not close issues. The machine has about 4 CPUs and 16 GB of memory, so run the heavy builds and suites one after the other. Work through to the end without asking for confirmation. Stop only if something truly blocks you, and then say exactly what.
