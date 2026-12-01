@AGENTS.md

# Claude Code specifics

Everything in `AGENTS.md` applies. This section covers how Claude Code carries out the parts that depend on the harness.

## Issue work

- Before starting an issue, add `agent: in-progress` to it. Work in a git worktree on the issue's branch, so parallel issues don't collide.
- Subagents (or agent teams) may take issues in parallel. Each one works only on its own issue's branch, and its commits and PR reference that issue.

## The single review round

After opening the PR for an issue:

1. **Review.** Spawn a subagent with fresh context to review the PR. Give it the issue, the PR diff, and `AGENTS.md`. Ask for concrete findings: file, line, the problem, and why it matters.
2. **Fix.** Fix the findings on the same branch with conventional commits. If a finding is wrong or out of scope, don't change the code; record why in the PR.
3. **Verify.** Spawn a second, separate subagent to check that each finding was fixed (or rightly declined). Give it the review findings and the new diff.
4. **Record.** Post a PR comment summarizing the findings, what was fixed, what was declined and why, and the verification result.
5. **Stop.** Switch the issue to `agent: review` and hand off to the maintainer. Don't run a second review round, even if verification notices something new. File it as a new issue instead.

## Hardware in the loop

Once the `sp1der` MCP server exists, use its tools for every capture: arm, wait, decode, measure, diff. When a tool returns an `operator_action`, show it to the user exactly as returned and wait. Never guess that a physical step happened.
