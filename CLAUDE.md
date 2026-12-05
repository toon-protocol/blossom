## Agent skills

### Issue tracker

Issues live in GitHub Issues on toon-protocol/blossom, via the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

The five default labels: needs-triage, needs-info, ready-for-agent, ready-for-human, wontfix. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: `GLOSSARY.md` and `docs/adr/` at the repo root. See `docs/agents/domain.md`.

## The AFK factory

`ready-for-agent` is the factory's queue (`docs/agents/triage-labels.md`). When an issue
carries it and its blockers are closed, `.github/workflows/agent-implement.yml` runs
`.sandcastle/agent-implement-issue.ts`, which runs `/mattpocock-skills:implement`, then
`/mattpocock-skills:code-review` against `main` in a fresh session, then the gate, then
pushes `sandcastle/issue-N` and opens a PR labelled `ready-for-human`. A failed run moves
the issue to `needs-triage`. Specs, blocked issues, issues with an open PR and any issue
labelled `wayfinder:*` are skipped (`.sandcastle/ready-issues.ts`). A human merges every PR.

**The gate reads its steps from CI.** The gate is the `run:` steps of the `gate` job
(else the `checks` job) of `.github/workflows/ci.yml` **on `main`**, in order. If there is
no `ci.yml`, no such job, or no runnable step, the gate runs nothing and logs that loudly.
Today the gate is the `gate` job of `.github/workflows/ci.yml`: formatting, clippy, unit tests
and the black-box suite against the binary, with no Docker.
Naming the first CI job `gate` (or `checks`) makes the factory gate on it with no further change.
The rule lives in one place, `gateFromCi` in `.sandcastle/run-gate.ts`, tested by
`.sandcastle/run-gate.test.ts`.

The runner's own commands, from `.sandcastle/`: `npm ci`, `npm test`, `npm run typecheck`.
The runner's only Node manifest is `.sandcastle/package.json`, separate from anything at
the repository root. The sandbox image is the shared
`ghcr.io/toon-protocol/sandcastle-agent`; this repo has no Dockerfile for it.
`close-linked-issues.yml` is identical in every factory repo. Its source is
`templates/factory/` in `toon-protocol/toon-meta`, so change it there first.

## The blob canister

`canister/` is its own Cargo workspace (own lockfile), built to wasm and tested under PocketIC
(`docs/adr/0004-the-blob-app-can-keep-its-bytes-in-a-canister.md`).

**Hard rule: local network only.** An agent runs the canister only against PocketIC or another
local network. It never holds a controller key or an identity for mainnet, and never buys or
sends cycles. No test touches mainnet.

**The second job.** The factory's gate reads only the `gate` job, which has no Internet Computer
tooling, so it cannot see the canister. A change to the canister, or to the backing that calls it,
must pass the `canister` job of `.github/workflows/ci.yml` before its PR is opened. Run every
`run:` step of that job yourself, in order, from `canister/`: today `cargo fmt --all --check`,
`cargo build --locked --target wasm32-unknown-unknown --release -p blob-canister`,
`cargo clippy --workspace --all-targets --locked -- -D warnings`, then
`POCKET_IC_BIN=$(../scripts/fetch-pocket-ic.sh) cargo test --workspace --locked` (the script is
pinned and hash-checked), then from the repo root, with the wasm built and `POCKET_IC_BIN` still set,
`BLOSSOM_TEST_BACKING=canister cargo test --locked --test blackbox --test canister_backing`: the
black-box suite on the canister backing. If the job and this list differ, the job wins.
