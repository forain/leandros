# LeandrOS

## Hard rules
- Release builds only; debug builds crash early.
- Limine base revision is at least 6. Never lower it.
- x86_64 and aarch64 must both build and pass.
- Never mention Claude or AI in commit messages or authorship.
- This repository is public: no real host names, addresses, serials, logins or keys.

## Build and test
- `./scripts/build-all.sh --arch x86_64|aarch64` builds, `./scripts/run-qemu.sh <arch>` starts the result.
- Guest tests: skill `run-leandros`. Where the `fleet` CLI is installed, test and merge through FleetCI (skill `fleet`) instead of local full runs.

## Orchestration
- The main session plans, briefs and merges the results; keep its context lean.
- `deep-reasoner`: hard faults, architecture, risky reviews. `fast-worker`: mechanical work, tests, measurements.
- High-stakes decisions: run `deep-reasoner` twice with slightly different framings and synthesize the best of both.
- The maintainer's detailed rules: `~/code/leandros-artifacts/orch/notes/RULES.md`, if it exists.
