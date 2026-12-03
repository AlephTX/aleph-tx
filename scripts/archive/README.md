# Archived Scripts (`scripts/archive/`)

This directory holds point-in-time campaign diagnostics, intermediate ablation scripts, one-off data checks, and their unit tests that are no longer on the active AlephTX 2.0 research/execution path.

Active research, breaker, lakehouse, and gate entry points remain in [`scripts/`](../) (see [`AGENTS.md`](../../AGENTS.md)).

To run archived tests cleanly against the active shared library modules:

```bash
PYTHONPATH=scripts:scripts/archive python3 -m unittest discover -s scripts/archive -p 'test_*.py'
```
