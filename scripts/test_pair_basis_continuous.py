"""Synthetic clock, rotation, stream health and duplicate-custody checks."""

import asyncio
import hashlib
import importlib.util
import json
import shutil
import struct
import tempfile
import unittest
from contextlib import ExitStack
from pathlib import Path
from unittest.mock import AsyncMock, Mock, patch

if __package__:
    from . import pair_basis_capture_chain as chain
    from . import pair_basis_continuous as source
    from . import pair_basis_continuous_check as audit
    from . import pair_basis_custody as custody
    from . import pair_basis_rehearsal as project
else:
    import pair_basis_capture_chain as chain
    import pair_basis_continuous as source
    import pair_basis_continuous_check as audit
    import pair_basis_custody as custody
    import pair_basis_rehearsal as project

MS = source.MS
OPEN = source.OPEN
TOOL = "6" * 64


def tick(w, ns):
    with (
        patch.object(chain.time, "time_ns", return_value=ns),
        patch.object(chain.time, "monotonic_ns", return_value=ns - 1000),
    ):
        w.emit("clock", dict(kind="tick", available_ns=ns))


class Volumes(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base = Path(tmp.name)
        self.folder = self.base / "source"

    def midnight(self):
        w = chain.Writer(self.folder, source.REGISTRATION, TOOL, 30)
        tick(w, (OPEN - 86400000) * MS - 1)
        tick(w, (OPEN - 86400000) * MS)
        return w.finish()["root"]

    def test_utc_rotation_and_pin(self):
        root = self.midnight()
        self.assertEqual([r["seq"] for r in chain.rows(self.folder, root)], [1, 2])
        with self.assertRaises(ValueError):
            list(chain.rows(self.folder, "3" * 64))
        with self.assertRaises(FileExistsError):
            chain.Writer(self.folder, source.REGISTRATION, TOOL, 30)

    def test_trailing_volume_rejected(self):
        self.midnight()
        (self.folder / "unexpected.gz").touch()
        with self.assertRaises(ValueError):
            list(chain.rows(self.folder))

    def test_duplicate_json_keys(self):
        with self.assertRaises(ValueError):
            chain.decode(b'{"i":1,"i":1}\n')

    def test_metadata_swap(self):
        self.midnight()
        shutil.copyfile(self.folder / "00000002.json", self.folder / "00000001.json")
        with self.assertRaises(ValueError):
            list(chain.rows(self.folder))

    def test_altered_bytes(self):
        self.midnight()
        with (self.folder / "00000001.gz").open("ab") as f:
            f.write(b"x")
        with self.assertRaises(ValueError):
            list(chain.rows(self.folder))

    def test_symlink_rejected(self):
        self.midnight()
        f = self.folder / "00000001.gz"
        f.unlink()
        f.symlink_to(self.folder / "00000002.gz")
        with self.assertRaises(ValueError):
            list(chain.rows(self.folder))

    def test_missing_bucket(self):
        writer = chain.Writer(self.folder, source.REGISTRATION, TOOL, 30)
        tick(writer, OPEN * MS)
        tick(writer, (OPEN + 60_000) * MS)
        writer.finish()
        with self.assertRaises(ValueError):
            list(chain.rows(self.folder))

    def test_rejected_clock_poisons_writer(self):
        writer = chain.Writer(self.folder, source.REGISTRATION, TOOL, 30)
        tick(writer, OPEN * MS)
        with self.assertRaises(ValueError):
            tick(writer, OPEN * MS - 1)
        with self.assertRaises(ValueError):
            writer.finish()
        writer.abort()
        self.assertFalse((self.folder / "complete.json").exists())
        with self.assertRaises(FileNotFoundError):
            list(chain.rows(self.folder))

    def test_diagnostic_cannot_cross_registered_cut(self):
        with patch.object(source.time, "time_ns", return_value=(OPEN - 1000) * MS), self.assertRaises(ValueError):
            source.capture(self.folder, 500, 30)
        self.assertFalse(self.folder.exists())

    def test_no_receiver_tape_into_rehearsal(self):
        w = chain.Writer(self.folder, source.REGISTRATION, TOOL, 900, assignment="a" * 64)
        tick(w, OPEN * MS)
        w.finish()
        with self.assertRaises(ValueError):
            audit.verify(self.folder)

    def test_exclusive_end(self):
        with ExitStack() as stack:
            p = project.Projection(self.folder, stack, 200)
            p.on = True
            p.expiry["AMZN", 0] = 200
            p.before(201, None)
            p.push(200, "arcus", dict(kind="book"), None)
            self.assertEqual(p.books["AMZN", 0].tell(), 0)

    def test_depth_layout(self):
        raw = project.row(
            300,
            dict(
                source_ms=203,
                wall_ns=204 * MS,
                available_ns=300 * MS,
                bids=[["11", "12"], ["10", "3"]],
                asks=[["13", "4"], ["15", "6"]],
            ),
        )
        r = struct.unpack("<28d", raw)
        self.assertEqual(r[:12], (300, 203, 11, 12, 13, 4, 203, 204, 10, 3, 15, 6))
        self.assertEqual(struct.unpack("<28d", project.row(400, None))[26], -1)

    def test_fx_probe_is_isolated(self):
        state = audit.Markets()
        msg = dict(
            arg=dict(channel="books5", instId="USDT-USD"),
            data=[dict(ts="1798380000000", seqId=11, bids=[["0.99", "3"]], asks=[["1", "4"]])],
        )
        quote = source.probe_quote(json.dumps(msg))
        state.step("probe", dict(kind="quote", quote=quote, received_ns=OPEN * MS, available_ns=OPEN * MS), OPEN, True)
        self.assertEqual(set(state.probe.book), {"USDT-USD"})
        self.assertFalse(state.fx.book)

    def test_heartbeat_never_refreshes_age(self):
        wire = Mock()
        wire.acks = dict.fromkeys(range(20))
        ws = Mock(send=AsyncMock(), recv=AsyncMock(side_effect=[TimeoutError(), '{"channel":"pong"}', EOFError()]))
        sink = Mock()
        writer = Mock()
        with self.assertRaises(EOFError):
            asyncio.run(source.regular_frames(ws, wire, writer, sink))
        self.assertEqual([c.args[1]["kind"] for c in sink.emit.call_args_list], ["ping", "pong"])
        writer.emit.assert_not_called()
        wire.decode.assert_not_called()

    def test_no_infinite_wait_for_heartbeat(self):
        wire = Mock()
        wire.acks = dict.fromkeys(range(20))
        ws = Mock(send=AsyncMock(), recv=AsyncMock(side_effect=TimeoutError()))
        with self.assertRaises(TimeoutError):
            asyncio.run(source.regular_frames(ws, wire, Mock(), Mock()))
        self.assertEqual(ws.send.await_count, 1)

    def test_gap_resets_heartbeat_and_aligned_counts(self):
        state = audit.Markets()
        with self.assertRaises(ValueError):
            state.step("health", dict(kind="pong", available_ns=MS), 1, True)
        state.hedge["regular"].online = True
        state.step("health", dict(kind="ping", available_ns=MS), 1, True)
        self.assertFalse(state.hedge["regular"].books)
        with self.assertRaises(ValueError):
            state.step("health", dict(kind="ping", available_ns=MS * 2), 2, True)

    def test_receiver_ignores_claimed_reviewer_without_valid_signatures(self):
        with self.assertRaises((KeyError, ValueError)):
            source.capture(self.folder, 0, 900, ({}, "1" * 64))
        self.assertFalse(self.folder.exists())

    def test_tie_conflict_unknown(self):
        a = dict(source_ms=2, bids=[["1", "2", 1]], asks=[["3", "5", 2]])
        b = dict(a, asks=[["3", "6", 2]])
        self.assertEqual(audit.choose(a, b), (None, "conflict"))
        self.assertIs(audit.choose(a, dict(b, source_ms=1))[0], a)


@unittest.skipUnless(importlib.util.find_spec("cryptography"), "optional receiver signature library")
class SignedReceipts(unittest.TestCase):
    def setUp(self):
        from cryptography.hazmat.primitives.asymmetric.ed25519 import (  # type: ignore[import-not-found]
            Ed25519PrivateKey,
        )

        self.keys = {k: Ed25519PrivateKey.generate() for k in ("authority", "receiver", "reviewer")}
        pub = {k: v.public_key().public_bytes_raw().hex() for k, v in self.keys.items()}
        self.anchor = pub.pop("authority")
        data = dict(
            request=custody.request(TOOL),
            issued_ms=OPEN - 3600000,
            **pub,
            **{
                k: hashlib.sha256(k.encode()).hexdigest()
                for k in ["isolation_evidence", "retention_evidence", "clock_evidence", "source_review"]
            },
        )
        self.env: dict = dict(
            statement=data, signatures={k: v.sign(chain.encode(data)).hex() for k, v in self.keys.items()}
        )

    def test_wrong_authority(self):
        from cryptography.exceptions import InvalidSignature  # type: ignore[import-not-found]

        with self.assertRaises(InvalidSignature):
            custody.check_assignment(self.env, "a" * 64, OPEN, TOOL)

    def test_no_self_appointment(self):
        self.env["statement"]["reviewer"] = self.env["statement"]["receiver"]
        with self.assertRaises(ValueError):
            custody.check_assignment(self.env, self.anchor, OPEN, TOOL)

    def test_preassignment_and_tool_binding(self):
        with self.assertRaises(ValueError):
            custody.check_assignment(self.env, self.anchor, OPEN - 4000000, TOOL)
        with self.assertRaises(ValueError):
            custody.check_assignment(self.env, self.anchor, OPEN, "b" * 64)

    def test_two_copies_and_signatures(self):
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            proof = base / "receipt"
            proof.mkdir(mode=0o700)
            original, copy = base / "original", base / "copy"
            assignment = custody.check_assignment(self.env, self.anchor, OPEN, TOOL)
            tape = chain.Writer(original, source.REGISTRATION, TOOL, 900, assignment)
            for i in range(96):
                tick(tape, (OPEN + i * custody.STEP) * MS)
            tape.finish()
            shutil.copytree(original, copy)
            (day,) = custody.volumes(original, assignment, TOOL, 1)
            now = OPEN + custody.DAY + 10
            msg = dict(day=day, previous=assignment, received_ms=now, independent_copy_sha256=day["manifest"])
            record = dict(
                statement=msg, **{k: self.keys[k].sign(chain.encode(msg)).hex() for k in ("receiver", "reviewer")}
            )
            self.assertEqual(
                custody.receipts(original, copy, proof, self.env, self.anchor, now, TOOL, 1, prepare=True), msg
            )
            chain.store(proof / "001.json", record)
            with self.assertRaises(ValueError):
                custody.receipts(original, copy, proof, self.env, self.anchor, now, TOOL, 1, prepare=True)
            with self.assertRaises(ValueError):
                custody.receipts(original, copy, proof, self.env, self.anchor, OPEN, TOOL, 1)

            def check(other):
                return custody.receipts(original, other, proof, self.env, self.anchor, now, TOOL, 1)

            result = check(copy)
            self.assertEqual(result["verified_signatures_days"], 1)
            self.assertIsNone(result["independence_verified"])
            self.assertFalse(result["scorable"])
            with self.assertRaises(ValueError):
                check(original)
            (copy / "00000096.gz").write_bytes(b"bad")
            with self.assertRaises(ValueError):
                check(copy)


if __name__ == "__main__":
    unittest.main()
