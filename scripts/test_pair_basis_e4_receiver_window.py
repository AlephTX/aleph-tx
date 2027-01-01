"""Simulated monotonic clock and datagrams. No production socket or process access."""

import contextlib
import io
import socket
import sys
import unittest
from pathlib import Path
from unittest.mock import MagicMock, Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_http as http
import pair_basis_e4_orders as orders
import pair_basis_e4_witness as witness

NS = 1_000_000_000
BOOT = "1" * 64
SENDER = (12, 23, BOOT, orders.meter.runner_epoch_digest(BOOT, 12, 34))
CHANNELS = (orders, http, witness)


class ReceiverWindowTests(unittest.TestCase):
    @staticmethod
    def listen(channel, *, full=True, exit_at=2, invalid="", mark=3):
        packet = {
            orders: orders.MARK.pack(b"AE44", NS + 1, mark),
            http: http.HEADER.pack(b"AE46", 1, NS, NS + 1, 12, 1, 429),
            witness: witness.HEADER.pack(b"AE47", 1, NS, NS + 1, 1, 12, 2, 1, 1, 0, 0, 429),
        }[channel]
        now = 0
        listener = MagicMock()

        def read(*_args):
            nonlocal now
            now += 1
            if now > 5:
                raise AssertionError("capture did not stop")
            if now != 1 and not (invalid == "late" and now == 3):
                raise TimeoutError
            pid = 13 if invalid == "credentials" else 12
            cred = [(socket.SOL_SOCKET, 2, orders.meter.wire.CRED.pack(pid, 23, 4))]
            return packet, cred, 0, None

        def tick(_pid):
            if invalid == "recycled" and now == 1:
                return 35
            if invalid == "returned" and now == 3:
                return 34
            if now >= exit_at:
                raise FileNotFoundError
            return 34

        listener.recvmsg.side_effect = read
        with (
            patch.object(orders.time, "monotonic_ns", side_effect=lambda: (now + 1) * NS),
            patch.object(orders.meter, "_start_ticks", side_effect=tick),
            patch.object(orders.meter, "_boot_domain", return_value=BOOT),
            patch.dict(vars(socket), {"SCM_CREDENTIALS": 2, "SO_PASSCRED": 16}),
            patch.object(socket, "socket", return_value=contextlib.nullcontext(listener)),
            patch.object(orders.meter.wire, "_align_socket_group"),
            patch.object(orders.os.path, "lexists", return_value=False),
        ):
            if channel is orders:
                return orders._listen(Mock(), 4, SENDER, 0, full_window=full)
            return http._listen(listener, 4, SENDER, schema=channel.SCHEMA, receive=channel._receive, full_window=full)

    def test_failed_and_successful_marks_only_shorten_default_capture(self):
        for mark in (2, 3):
            for full, duration in ((False, 2), (True, 4)):
                record = self.listen(orders, full=full, exit_at=10, mark=mark)
                self.assertEqual(record["end_ns"] - record["start_ns"], duration * NS)
                self.assertEqual(orders._events(record)[0], [(NS + 1, mark)])

    def test_exit_keeps_full_receivers_listening_without_fabricating_frames(self):
        for channel in CHANNELS:
            for full, duration in ((False, 2), (True, 4)):
                record = self.listen(channel, full=full, exit_at=1)
                self.assertEqual(record["end_ns"] - record["start_ns"], duration * NS)
                self.assertEqual((len(record["frames"]), record["errors"]), (1, 0))
                self.assertEqual(record["frames"][0]["received_ns"], 2 * NS)
                if channel is http:
                    self.assertEqual(http.replay(record)[1].status, 429)
                elif channel is witness:
                    self.assertEqual(witness.replay(record)[1].status, 429)

    def test_untrusted_sender_ends_actual_capture_early_with_error(self):
        for channel in CHANNELS:
            with self.assertRaises(ValueError):
                self.listen(channel, exit_at=0)
            for fault in ("recycled", "credentials", "returned", "late"):
                record = self.listen(channel, invalid=fault)
                self.assertEqual(record["errors"], 1)
                self.assertLess(record["end_ns"] - record["start_ns"], 4 * NS)
                self.assertEqual(len(record["frames"]), int(fault in ("returned", "late")))

    def test_full_window_is_explicit_at_all_three_cli_entry_points(self):
        for channel in CHANNELS:
            for flags in ([], ["--full-window"]):
                args = ["capture", "--socket", "/synthetic", "--seconds", "40", "--output", "/synthetic2", *flags]
                with (
                    patch.object(sys, "argv", args),
                    patch.object(channel, "collect", return_value={}) as collector,
                    contextlib.redirect_stdout(io.StringIO()),
                ):
                    if channel is witness:
                        self.assertEqual(http._main(channel.collect, channel.__doc__), 0)
                    else:
                        self.assertEqual(orders.main() if channel is orders else http.main(), 0)
                    self.assertEqual(collector.call_args.kwargs, {"full_window": bool(flags)})


if __name__ == "__main__":
    unittest.main()
