# AlephTX engineering guide

## Sensitive data and Git

Keep credentials, private account and runtime records, and uncertain artifacts
out of Git and tool output. Use synthetic or irreversibly redacted fixtures.
Review explicit paths before staging, staged blobs before committing, and every
outgoing commit before pushing. On a finding, stop the push or unstage the
affected paths and preserve local evidence. Report paths, categories, line
numbers, and commit IDs. Commit and push only when requested for the change.
Verify the destination and use a Conventional Commit subject.

## Working boundaries

Use offline tests and replay by default. Orders, cancellations, deployments,
restarts, and account or recovery changes require explicit authorization.
Read the [trading runbook](docs/LIVE_TRADING.md) and the route's own runbook
before operating a runner; `make trade MODE=check` validates only the
`lighter_inventory_mm` profile, so other runners need their own `--check`,
`--shadow` and `--canary-preflight`.
Keep sealed research holdouts W41–W43 inaccessible during development.

Preserve local changes and runtime evidence. Check the ignored
`AGENT_HANDOFF.md` for locks and pending work. Update its live state and newest
10 entries after milestones, archiving overflow under `.agent-state/archive/`.

Start with the [README](README.md) for current capabilities and entry points.
