# Contributing to SP1der

Thanks for your interest. SP1der is developed by a human maintainer working with coding agents, and both follow the same workflow. Agents also read [AGENTS.md](AGENTS.md), which adds project rules and safety constraints that apply to everyone.

## Workflow

1. **Start from an issue.** Open or pick a GitHub Issue before writing code. Keep each issue to one understandable unit of work, such as one feature or one bug fix. Not one issue per function, and not one issue for "everything in M2".
2. **Branch per issue.** Name it `<type>/<issue#>-<short-slug>`, for example `fix/14-dma-overflow-flag`.
3. **Conventional commits.** Format: `type(scope): subject`.
   - **Types:** `feat`, `fix`, `docs`, `chore`, `test`, `ci`, `refactor`, `perf`, `build`.
   - **Scopes:** `firmware`, `proto`, `core`, `cli`, `mcp`, `web`, `hardware`, `enclosure`, `docs`, `ci`.
   - **Mapping to labels:** see the table in [AGENTS.md](AGENTS.md#commit-types-scopes-and-labels).
4. **One PR per issue.**
   - **Title:** must be a conventional commit (for example `feat(core): add .sp1cap reader and writer`), because it becomes the commit message on `main`.
   - **Body:** start with `Closes #N`.
   - **Checks:** CI checks the title (type and, if present, scope must be from the lists above), and runs `cargo fmt`, `clippy`, `doc`, the tests, the WASM and `no_std` builds, and an MSRV check. Run the commands in [AGENTS.md](AGENTS.md#build-and-test) locally first.
5. **Review.** Each PR gets one review round: findings are raised, fixed (or declined with a reason), and checked. Then it's ready for the maintainer.
6. **Merging.** The maintainer squash-merges to `main`. The squash commit uses the PR title and body.

## Labels

| Group | Labels |
| --- | --- |
| Type (one per issue) | `type: feat`, `type: fix`, `type: docs`, `type: chore`, `type: test`, `type: ci`. Refactor and perf work uses `type: chore`; build work uses `type: ci`. |
| Area | `area: firmware`, `area: core`, `area: cli-mcp`, `area: web`, `area: hardware`, `area: enclosure`. Protocol (`proto`) work uses `area: core`. |
| Milestone | `milestone: m0` to `milestone: m6` (see [docs/architecture.md](docs/architecture.md#milestones)). M5b issues use `milestone: m5`. |
| Agent status | `agent: in-progress`, `agent: review` |

## Hardware safety

If you are working on firmware or hardware, read the hard rules in [AGENTS.md](AGENTS.md#hard-rules) first. In particular, the analyzer must never drive a console-facing line.

## EXI facts

Behavior we rely on is tracked in [docs/exi-facts.md](docs/exi-facts.md). If your change confirms or refutes one of those facts, update that file in the same PR, with the source.
