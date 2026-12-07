# Agent instructions for SP1der

This file is the canonical instruction set for every coding agent working in this repository: Claude Code (via `CLAUDE.md`), OpenCode, and any other harness. Human contributors should read [CONTRIBUTING.md](CONTRIBUTING.md), which describes the same workflow.

## What this project is

SP1der is an open-source EXI bus analyzer and development board for the GameCube's Serial Port 1 (SP1). It plugs into SP1 with no console modifications. It carries an RP2350 logic analyzer (a Raspberry Pi Pico 2) connected to the host over USB, and a socket for a device-under-test (DUT) board.

A coding agent can arm, trigger, and read captures on its own. A human operator handles only physical steps: power, discs, memory cards, and plugging the board in.

DUT projects live in their own repositories. SP1der must work for any DUT a user builds. It must never assume a particular DUT project, chip, or firmware language.

- Architecture and milestones: [docs/architecture.md](docs/architecture.md)
- EXI facts and their verification status: [docs/exi-facts.md](docs/exi-facts.md)
- Decisions and their rationale: [docs/decisions.md](docs/decisions.md)
- Toolchain and WSL2 setup: [docs/dev-environment.md](docs/dev-environment.md)

## Current status

Milestone **M0** (tooling skeleton) is in progress: the Cargo workspace, the `.sp1cap` capture format, the generic EXI decoder, `sp1der decode`, and the device interface with a simulated device behind `sp1der info` and `sp1der capture`, all tested against committed synthetic captures. The analyzer firmware (`crates/sp1der-fw`) is a compile-only skeleton for M1: draft PIO programs, DMA ring buffer and the USB capture interface, not yet run on hardware. There is no host USB backend, MCP server or GUI yet.

## Repository layout

All SP1der code lives in this repository. The host and WASM crates form the root Cargo workspace. The firmware is a separate Cargo workspace under `crates/sp1der-fw`, excluded from the root one, so root `cargo` commands never mix targets ([decision 13](docs/decisions.md)).

| Path | Crate / content | Notes |
| --- | --- | --- |
| `crates/sp1der-proto` | Wire format shared by firmware and host: USB packets, capture records, command set | `no_std`. The **only** place a byte that crosses USB is defined. |
| `crates/sp1der-capture` | Hardware-independent half of the firmware's capture: PIO programs, stream parser, EXI assumptions, self-test traffic | `no_std`, root workspace member, so `cargo test` covers it. The firmware and (later) the host self-test use it. |
| `crates/sp1der-fw` | Analyzer firmware (embassy-rp): PIO capture, DMA, USB today; debug probe and current monitor later. A compile-only skeleton until M1; see its [README](crates/sp1der-fw/README.md). | Own Cargo workspace, target `thumbv8m.main-none-eabihf`, own `Cargo.lock`. Build from inside its directory. |
| `crates/sp1der-core` | `.sp1cap` format, generic EXI decoder, device decoders (SD-in-SPI, boot ROM, RTC/SRAM, BBA), the `Device` interface and the simulated device (`device`, `device::sim`) | No OS dependencies, so it also builds for `wasm32-unknown-unknown` |
| `crates/sp1der` | One binary: the CLI (`sp1der decode`, `info`, `capture` today), plus `sp1der mcp` later (an MCP server over stdio, using `rmcp`) | USB access through `nusb` (later) |
| `crates/sp1der-web` | Browser GUI (WebUSB live view plus an offline `.sp1cap` viewer). Not created yet. | `sp1der-core` compiled to WASM, served as a static site |
| `fixtures/` | Committed sample captures and expected decoder output | Generated; see [docs/sp1cap-format.md](docs/sp1cap-format.md#sample-captures) |
| `hardware/` | KiCad project for the SP1der board | CERN-OHL-S-2.0 (license file added with the first hardware files) |
| `enclosure/` | Parametric enclosure source plus STL/STEP exports | CERN-OHL-S-2.0, like `hardware/`. Started only after the board outline is verified (M3). |
| `docs/` | Project documentation | |

Update this table when paths change.

## Build and test

Run these from the repository root. They cover the host crates only; none of them touch the firmware workspace.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build -p sp1der-core --target wasm32-unknown-unknown   # sp1der-core must stay OS-free
cargo build -p sp1der-proto --target thumbv8m.main-none-eabihf   # sp1der-proto must stay no_std
cargo build -p sp1der-capture --target thumbv8m.main-none-eabihf # so must sp1der-capture
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps

cargo run -p sp1der -- decode fixtures/synthetic-basic.sp1cap --limit 20
cargo run -p sp1der -- capture --sim --max-tx 100 -o /tmp/sim.sp1cap   # no hardware needed
```

Without hardware, use the simulated device: `--sim` (synthetic traffic) or `--sim-replay FILE` (replay a capture). Fault injection flags (`--sim-no-trigger`, `--sim-overflow-at N`, `--sim-truncate-at N`) exercise the timeout, overflow and broken-stream paths. See `sp1der capture --help`.

After an intentional change to the synthetic generator, the format or the decoder output, regenerate the fixtures and review the diff:

```sh
SP1DER_BLESS=1 cargo test -p sp1der-core --test fixtures
SP1DER_BLESS=1 cargo test -p sp1der --test decode_cli
```

### Firmware

The firmware builds from its own directory (it is its own workspace). It needs the `thumbv8m.main-none-eabihf` target, and [probe-rs](https://probe.rs) with a debug probe to flash and read logs. Pre-1.0 embassy crates are pinned to exact versions in its `Cargo.toml`.

```sh
rustup target add thumbv8m.main-none-eabihf
cd crates/sp1der-fw
cargo fmt --check
cargo clippy --locked -- -D warnings
cargo build --locked
cargo build --locked --release
cargo run --release   # flash with probe-rs and stream the defmt log
```

Changes to `sp1der-proto` or `sp1der-capture` must keep the firmware building: run these too when you touch them.

### CI

GitHub Actions runs two workflows on every pull request. Both should be green before the maintainer merges.

- **PR title** ([.github/workflows/pr-title.yml](.github/workflows/pr-title.yml)) fails unless the PR title is a Conventional Commit using one of the types and, if present, one of the scopes listed under [Commit types, scopes, and labels](#commit-types-scopes-and-labels). The scope is optional. The check re-runs when the title is edited.
- **Rust** ([.github/workflows/rust.yml](.github/workflows/rust.yml)) also runs on every push to `main`. It runs the commands above on stable Rust, with `--locked` where applicable: fmt, clippy and doc; tests; and the `wasm32-unknown-unknown` and `thumbv8m.main-none-eabihf` builds (sp1der-proto and sp1der-capture). An MSRV job runs `cargo check --locked --all-targets` on the `rust-version` read from the root `Cargo.toml` (currently 1.88), so changing that field is enough.

The Rust workflow also has a `firmware` job that runs `cargo fmt --check`, `cargo clippy --locked -- -D warnings`, `cargo build --locked` and `cargo build --locked --release` inside `crates/sp1der-fw`. It needs no extra tools: the stack guard uses the Cortex-M33's MSPLIM register instead of `flip-link`.

Third-party actions are pinned to full commit SHAs, with the version in a comment. Update the SHA and the comment together.

## Hard rules

1. **The analyzer never drives a console-facing line.** Capture inputs stay inputs. The self-test generator must refuse to start if it sees EXI clock activity. It must never be enabled while the board is in a console, or while a DUT is fitted and not held in reset, because the DUT drives the same nets.
2. **One definition of the wire format.** Every byte that crosses USB is defined in `sp1der-proto` and nowhere else. The firmware and the host must never keep their own copies.
3. **No assumptions about the DUT.** SP1der must work for DUT firmware written in C or Rust, and for non-RP2350 DUTs on the generic DUT port. Flashing (via probe-rs), logs, and power measurement must stay generic.
4. **EXI facts are hypotheses until verified.** [docs/exi-facts.md](docs/exi-facts.md) marks each one. When you confirm or refute a fact from source code, datasheets, or captures, update that file with the source in the same PR. Never write code that silently depends on an unverified fact. Reference it and keep it easy to change.
5. **Compact output.** CLI and MCP output defaults to one line per transaction, with a default line limit, paging, filters, and collapsing of repeated lines. Never dump unbounded captures into an agent's context.
6. **Physical steps go through the operator.** Anything that needs a human (power, cables, discs, memory cards) is surfaced as an explicit operator action. A wait always has a timeout and never hangs.
7. **Trademarks.** Don't use "Nintendo" or "GameCube" in product names, logos, or crate names. Descriptive use ("for GameCube") in prose is fine.

## Git and GitHub workflow

This workflow is required for all changes.

1. **Issues first.** Every change starts from a GitHub Issue. One issue is one unit of work a human can easily understand: a single feature or a single bug fix. Don't split work so finely that it clutters the tracker; for example, CRUD for one resource is one issue.
2. **Labels.** Give every issue one `type: …` label, at least one `area: …` label when code or design files are involved, and a `milestone: mN` label when it belongs to one. Use the mapping table below. While an agent is working on it, add `agent: in-progress`. When its PR is open and in review, switch that to `agent: review`.
3. **Branches.** Work on a branch named `<type>/<issue#>-<short-slug>`, for example `feat/3-capture-file-format`. Use one branch per issue, and never commit to `main` directly.
4. **Conventional commits.** Every commit is `type(scope): subject` ([Conventional Commits](https://www.conventionalcommits.org/)). See the mapping table below for which types and scopes to use, and which labels they correspond to.
5. **One PR per issue.** Open it when the work is ready for review. The **PR title must itself be a conventional commit**, because it becomes the squash-merge commit subject on `main`. The PR body becomes the commit body, so start it with `Closes #N`.
6. **One review round, no more.** After opening the PR, run exactly one review, fix, and verify cycle (see `CLAUDE.md` for how Claude Code does it). Don't start a second review round: reviewers always find something new.
7. **The maintainer merges.** Agents never merge PRs. The maintainer squash-merges to `main`.

### Commit types, scopes, and labels

| Commit type | Issue label |
| --- | --- |
| `feat`, `fix`, `docs`, `chore`, `test`, `ci` | The matching `type: …` label |
| `refactor`, `perf` | `type: chore` |
| `build` | `type: ci` |

| Commit scope | Issue label |
| --- | --- |
| `firmware` | `area: firmware` |
| `proto` | `area: core`, plus `area: firmware` when the firmware side changes too |
| `core` | `area: core` |
| `cli`, `mcp` | `area: cli-mcp` |
| `web` | `area: web` |
| `hardware` | `area: hardware` |
| `enclosure` | `area: enclosure` |
| `docs`, `ci` | No area label needed |

Milestone labels are `milestone: m0` to `milestone: m6`. M5b (browser GUI) issues use `milestone: m5`.

## Conventions

- Rust stable (edition 2024), `cargo fmt`, and `cargo clippy` with no warnings. Pin pre-1.0 embedded crates (`embassy-rp`, `embassy-executor`, `embassy-usb`) to exact versions.
- Keep `sp1der-core` free of OS dependencies so it builds for WASM.
- Tests that need hardware are marked and skipped by default. Everything else runs in CI against committed sample captures.
- Prose in docs: short sentences, concrete numbers with units, and sources linked beside any external fact.

## Development environment notes

WSL2 is a supported development environment. USB devices reach WSL2 through usbipd-win, and boards re-enumerate on reset. See [docs/dev-environment.md](docs/dev-environment.md) before debugging "device not found" problems.
