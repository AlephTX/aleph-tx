# Archived Scripts (`scripts/archive/`)

This directory holds point-in-time campaign diagnostics, intermediate ablation scripts, one-off data checks, and their unit tests that are no longer on the active AlephTX 2.0 research/execution path.

Active research, breaker, lakehouse, and gate entry points remain in [`scripts/`](../) (see [`AGENTS.md`](../../AGENTS.md)).

Run archived commands from the repository root with the active modules on the import path, for example `PYTHONPATH=scripts python3 scripts/archive/replay_ten_hour_arbitrage.py --help`.

To run archived tests cleanly against the active shared library modules:

```bash
PYTHONPATH=scripts:scripts/archive python3 -m unittest discover -s scripts/archive -p 'test_*.py'
```
