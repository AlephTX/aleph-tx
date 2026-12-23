"""Exercise the monitor's real urllib hook without contacting a venue."""

import json
import socket
import struct
import tempfile
import threading
import unittest
from pathlib import Path
from unittest.mock import patch
from urllib.request import Request, build_opener

if __package__:
    from . import monitor
else:
    import monitor


class EgressTest(unittest.TestCase):
    def test_unavailable_receiver_and_failed_http_are_counted(self):
        self.assertIsNone(monitor.egress_opener("relative"))
        with tempfile.TemporaryDirectory(dir="/tmp") as directory:
            path = str(Path(directory) / "d")
            handler = monitor.EgressHandler(path)
            self.addCleanup(handler.sender.close)
            req = Request("https://api.arcus.xyz/v1/positions?account=synthetic")
            self.assertIs(handler.https_request(req), req)
            with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as receiver:
                receiver.bind(path)
                receiver.settimeout(1)
                opener = build_opener(handler)
                with patch.object(monitor, "_egress_open", opener.open), \
                        patch.object(opener, "_open", side_effect=TimeoutError):
                    with self.assertRaises(TimeoutError):
                        monitor.request_json("https://api.hyperliquid.xyz/info",
                                             {"type": "clearinghouseState", "user": "synthetic"})
                self.assertIs(handler.https_request(req), req)
                unknown = Request("https://api.hyperliquid.xyz/info", data=json.dumps({"type": "new"}).encode())
                handler.https_request(unknown)
                handler.https_request(Request("https://example.invalid"))
                for index, (kind, weight) in enumerate(((1, 2), (4, 2), (3, 0)), 2):
                    magic, seq, ns, code, cost = struct.unpack("!4sQQBI", receiver.recv(100))
                    self.assertEqual((magic, seq, code, cost), (b"AE41", index, kind, weight))
                    self.assertGreater(ns, 0)
                receiver.setblocking(False)
                with self.assertRaises(BlockingIOError):
                    receiver.recv(1)

    def test_concurrent_requests_preserve_monotonic_order(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as directory:
            path = str(Path(directory) / "d-conc")
            handler = monitor.EgressHandler(path)
            self.addCleanup(handler.sender.close)
            with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as receiver:
                receiver.bind(path)
                receiver.settimeout(2)
                req = Request("https://api.arcus.xyz/v1/positions?account=synthetic")

                def worker():
                    for _ in range(16):
                        handler.https_request(req)

                threads = [threading.Thread(target=worker) for _ in range(4)]
                for thread in threads:
                    thread.start()
                for thread in threads:
                    thread.join()

                last_seq = 0
                last_ns = 0
                received = 0
                while received < 64:
                    try:
                        frame = receiver.recv(100)
                    except TimeoutError:
                        break
                    magic, seq, ns, code, cost = struct.unpack("!4sQQBI", frame)
                    self.assertEqual((magic, code, cost), (b"AE41", 4, 2))
                    self.assertGreater(seq, last_seq)
                    self.assertGreaterEqual(ns, last_ns)
                    last_seq, last_ns = seq, ns
                    received += 1
                self.assertGreater(received, 0)
