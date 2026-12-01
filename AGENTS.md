# Agent instructions for SP1der

This file is the canonical instruction set for every coding agent working in this repository: Claude Code (via `CLAUDE.md`), OpenCode, and any other harness. Human contributors should read [CONTRIBUTING.md](CONTRIBUTING.md), which describes the same workflow.

## What this project is

SP1der is an open-source EXI bus analyzer and development board for the GameCube's Serial Port 1 (SP1). It plugs into SP1 like the original Broadband Adapter. It carries an RP2350 logic analyzer connected to the host over USB-C, and a socket for a device-under-test (DUT) board.

A coding agent can arm, trigger, and read captures on its own. A human operator handles only physical steps: power, discs, memory cards, and plugging the board in.

The first DUT will be a Wi-Fi BBA emulator, which is developed in a **separate project**. SP1der must never depend on that project's choices.

- Architecture and milestones: [docs/architecture.md](docs/architecture.md)
- EXI facts and their verification status: [docs/exi-facts.md](docs/exi-facts.md)
- Decisions and their rationale: [docs/decisions.md](docs/decisions.md)
- Toolchain and WSL2 setup: [docs/dev-environment.md](docs/dev-environment.md)

## Current status

Planning is done, and no code exists yet. The next milestone is **M0**, a tooling skeleton: the Cargo workspace, the capture file format, the generic EXI decoder, and a CLI tested against synthetic captures. Build and test commands get added here when M0 lands.

## Planned repository layout

All SP1der code, firmware and host, lives in one Cargo workspace.

| Path | Crate / content | Notes |
| --- | --- | --- |
| `crates/sp1der-proto` | Wire format shared by firmware and host: USB packets, capture records, command set | `no_std`. The **only** place a byte that crosses USB is defined. |
| `crates/sp1der-fw` | Analyzer firmware (embassy-rp: PIO capture, DMA, USB, debug probe, current monitor) | Target `thumbv8m.main-none-eabihf` |
| `crates/sp1der-core` | `.sp1cap` format, generic EXI decoder, device decoders (SD-in-SPI, boot ROM, RTC/SRAM, BBA) | No OS dependencies, so it also builds for `wasm32-unknown-unknown` |
| `crates/sp1der` | One binary: the CLI, plus `sp1der mcp` (an MCP server over stdio, using `rmcp`) | USB access through `nusb` |
| `crates/sp1der-web` | Browser GUI (WebUSB live view plus an offline `.sp1cap` viewer) | `sp1der-core` compiled to WASM, served as a static site |
| `hardware/` | KiCad project for the SP1der board | CERN-OHL-S-2.0 (license file added with the first hardware files) |
| `enclosure/` | Parametric enclosure source plus STL/STEP exports | Started only after the board outline is verified (M3) |
| `docs/` | Project documentation | |

Paths are planned and may change when M0 creates them. Update this table when they do.

## Hard rules

1. **The analyzer never drives a console-facing line.** Capture inputs stay inputs. The self-test generator must refuse to start if it sees EXI clock activity, and must never be enabled while the board is in a console.
2. **One definition of the wire format.** Every byte that crosses USB is defined in `sp1der-proto` and nowhere else. The firmware and the host must never keep their own copies.
3. **No assumptions about the DUT.** SP1der must work for DUT firmware written in C or Rust, and for non-RP2350 DUTs on the generic DUT port. Flashing (via probe-rs), logs, and power measurement must stay generic.
4. **EXI facts are hypotheses until verified.** [docs/exi-facts.md](docs/exi-facts.md) marks each one. When you confirm or refute a fact from source code, datasheets, or captures, update that file with the source in the same PR. Never write code that silently depends on an unverified fact. Reference it and keep it easy to change.
5. **Compact output.** CLI and MCP output defaults to one line per transaction, with a default line limit, paging, filters, and collapsing of repeated lines. Never dump unbounded captures into an agent's context.
6. **Physical steps go through the operator.** Anything that needs a human (power, cables, discs, memory cards) is surfaced as an explicit operator action. A wait always has a timeout and never hangs.
7. **Trademarks.** Don't use "Nintendo" or "GameCube" in product names, logos, or crate names. Descriptive use ("for GameCube") in prose is fine.

## Git and GitHub workflow

This workflow is required for all changes.

1. **Issues first.** Every change starts from a GitHub Issue. One issue is one unit of work a human can easily understand: a single feature or a single bug fix. Don't split work so finely that it clutters the tracker; for example, CRUD for one resource is one issue.
2. **Labels.** Give every issue one `type: …` label, at least one `area: …` label when code is involved, and a `milestone: mN` label when it belongs to one. While an agent is working on it, add `agent: in-progress`. When its PR is open and in review, switch that to `agent: review`.
3. **Branches.** Work on a branch named `<type>/<issue#>-<short-slug>`, for example `feat/3-capture-file-format`. Use one branch per issue, and never commit to `main` directly.
4. **Conventional commits.** Every commit is `type(scope): subject` ([Conventional Commits](https://www.conventionalcommits.org/)). The types match the `type:` labels: `feat`, `fix`, `docs`, `chore`, `test`, `ci`, plus `refactor`, `perf`, and `build` when they fit. Scopes are the areas: `firmware`, `proto`, `core`, `cli`, `mcp`, `web`, `hardware`, `enclosure`, `docs`, `ci`.
5. **One PR per issue.** Open it when the work is ready for review. The **PR title must itself be a conventional commit**, because it becomes the squash-merge commit subject on `main`. The PR body becomes the commit body, so start it with `Closes #N`.
6. **One review round, no more.** After opening the PR, run exactly one review, fix, and verify cycle (see `CLAUDE.md` for how Claude Code does it). Don't start a second review round: reviewers always find something new.
7. **The maintainer merges.** Agents never merge PRs. The maintainer squash-merges to `main`.

## Conventions

- Rust stable, `cargo fmt`, and `cargo clippy` with no warnings once the workspace exists. Pin pre-1.0 embedded crates (embassy, rp235x-hal) to exact versions.
- Keep `sp1der-core` free of OS dependencies so it builds for WASM.
- Tests that need hardware are marked and skipped by default. Everything else runs in CI against committed sample captures.
- Prose in docs: short sentences, concrete numbers with units, and sources linked beside any external fact.

## Development environment notes

The maintainer develops on Arch Linux under WSL2. USB devices reach WSL2 through usbipd-win, and boards re-enumerate on reset. See [docs/dev-environment.md](docs/dev-environment.md) before debugging "device not found" problems.
