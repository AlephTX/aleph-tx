import json
import os
from pathlib import Path
import tempfile
import threading
import unittest

import archive_public_capture
from archive_public_capture import ingest, prepare_verified_stream, records, verify_stream_cache
from compact_replay_inputs import compact, digest, restore
from public_replay_sources import funding_samples, trade_events


class PublicArchiveTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.t = 1_800_000_000_000

    def row(self, source, event, offset, market=None, payload=None):
        row = {'source': source, 'event': event, 'received_at_ms': self.t + offset,
               'available_at_ms': self.t + offset + 1}
        if market is not None:
            row['market'] = market
        if payload is not None:
            row['payload'] = payload
        return row

    def capture(self, rows):
        source = self.root / 'capture.ndjson'
        source.write_text(''.join(json.dumps(row) + '\n' for row in rows))
        archive = self.root / 'archive'
        ingest(source, archive)
        return source, archive

    def test_venue_partition_preserves_equal_time_order_and_session_boundaries(self):
        rows = [self.row('hyperliquid', 'connected', 0),
                self.row('lighter', 'message', 0, payload={'channel': 'order_book:0'}),
                self.row('lighter_robinhood', 'message', 0, payload={'channel': 'order_book:0'}),
                self.row('hyperliquid', 'message', 0, 'xyz:NVDA', {'channel': 'l2Book'}),
                self.row('hyperliquid', 'disconnect', 3_600_000),
                self.row('collector', 'end', 3_600_001)]
        source, archive = self.capture(rows)
        self.assertEqual(b''.join(records(archive)), source.read_bytes())
        self.assertTrue((archive / 'hyperliquid/hip3-xyz').is_dir())
        self.assertTrue((archive / 'lighter/core').is_dir())
        self.assertTrue((archive / 'lighter/robinhood').is_dir())
        shard = next(archive.rglob('*.gz'))
        shard.write_bytes(shard.read_bytes() + b'corruption')
        with self.assertRaisesRegex(ValueError, 'shard hash'):
            list(records(archive))

    def test_arcus_funding_archive_round_trip(self):
        funding = self.row('arcus_funding', 'message', 0, 'SYN-USD',
                           {'channel': 'market_ctx', 'id': 'SYN-USD', 'contents': {}})
        source, archive = self.capture([funding, self.row('collector', 'end', 1)])
        self.assertTrue((archive / 'arcus/mainnet/arcus_funding').is_dir())
        self.assertEqual(b''.join(records(archive)), source.read_bytes())
        self.assertEqual([json.loads(row) for row in records(archive, source='arcus_funding')], [funding])

    def test_trade_recovery_discards_cached_prints_but_preserves_disconnect(self):
        def trade(at, stamp, ident):
            return self.row('hyperliquid_trades', 'message', at, 'BTC', {'data': [
                {'coin': 'BTC', 'side': 'B', 'px': '100.01', 'sz': '0.1', 'tid': ident, 'time': self.t + stamp}]})

        def ack(at):
            return self.row('hyperliquid_trades', 'subscribed', at, 'BTC', {'type': 'trades', 'coin': 'BTC'})

        _, archive = self.capture([ack(1), trade(2, 1, 5),
            self.row('hyperliquid_trades', 'disconnect', 3, 'BTC'),
            self.row('hyperliquid_trades', 'connected', 4, 'BTC'), ack(5),
            trade(6, 1, 5), trade(7, 4, 6), trade(8, 6, 7), self.row('collector', 'end', 9)])
        events = list(trade_events(archive, 'hyperliquid', 'BTC', 1))
        self.assertEqual([e.get('online') for e in events if e['kind'] == 'trade_feed'], [True, False, True])
        self.assertEqual([e['source_ms'] for e in events if e['kind'] == 'trade'], [self.t + 1, self.t + 6])

    def test_venue_trade_updates_preserve_source_time_after_reconnect(self):
        cases = [('lighter_trades', 'lighter', '1'),
                 ('lighter_robinhood_trades', 'lighter_robinhood', '1'),
                 ('extended_trades', 'extended', 'BTC-USD')]
        for source, venue, market in cases:
            with self.subTest(venue=venue):
                def publication(at, stamp, trade_id, *, subscribed):
                    if source != 'extended_trades':
                        payload = {'type': 'subscribed/trade' if subscribed else 'update/trade',
                                   'channel': 'trade:1', 'trades': [{'trade_id': trade_id, 'market_id': 1,
                                   'timestamp': self.t + stamp, 'price': '100', 'size': '0.1', 'is_maker_ask': True}]}
                    else:
                        payload = {'seq': 1 if subscribed else 2, 'data': [{'m': market, 'i': trade_id,
                                   'T': self.t + stamp, 'p': '100', 'q': '0.1', 'S': 'BUY', 'tT': 'TRADE'}]}
                    return self.row(source, 'message', at, market if venue == 'extended' else None, payload)

                # The venue clock trails the receiver by tens of milliseconds.
                # The update follows a new subscription but has an earlier venue time.
                events = [publication(20, 1, 1, subscribed=True), publication(24, 10, 2, subscribed=False),
                          self.row(source, 'disconnect', 30), publication(40, 20, 3, subscribed=True),
                          publication(45, 22, 4, subscribed=False),
                          self.row('collector', 'end', 50)]
                source_file = self.root / f'{venue}.ndjson'
                source_file.write_text(''.join(json.dumps(row) + '\n' for row in events))
                archive = self.root / f'{venue}-archive'
                ingest(source_file, archive)
                replay = list(trade_events(archive, venue, market, 0))
                self.assertEqual([row.get('online') for row in replay if row['kind'] == 'trade_feed'], [True, False, True])
                self.assertEqual([(row['at_ms'], row['source_ms']) for row in replay if row['kind'] == 'trade'],
                                 [(self.t + 25, self.t + 10), (self.t + 46, self.t + 22)])

    def test_funding_availability_comes_from_receive_time(self):
        _, archive = self.capture([self.row('hyperliquid_funding', 'message', 8000, 'ETH', {'data': [
            {'coin': 'ETH', 'fundingRate': '-0.0001', 'time': self.t + 76}]}), self.row('collector', 'end', 9000)])
        sample, = funding_samples(archive)
        self.assertEqual(sample['available_at_ms'], self.t + 8001)
        self.assertEqual(sample['rates'][0]['slot_ms'], self.t)
        self.assertEqual(sample['rates'][0]['rate_bps'], '-1.0000')

    def test_compaction_requires_rebuilt_hash_and_restores_legacy_path(self):
        paths = ['results/a/inputs/BTC-1.ndjson', 'results/b/inputs/BTC-1.ndjson', 'results/c/inputs/BTC-1.ndjson']
        for i, name in enumerate(paths):
            path = self.root / name
            path.parent.mkdir(parents=True)
            path.write_bytes(b'{"frame":1}\n' if i < 2 else b'{"frame":2}\n')
        expected = digest(self.root / paths[0])
        proof = self.root / 'proof.json'
        proof.write_text(json.dumps({'stage': 'complete', 'assets': {'BTC': {'partition_payload_matches': True,
            'compiled_matches': True, 'matched_inputs': [{'name': 'BTC-1.ndjson', 'sha256': expected}]}}}))
        store = self.root / 'results/store'
        alias = self.root / 'results/alias'
        alias.symlink_to(self.root / 'results/a', target_is_directory=True)
        paths.append('results/alias/inputs/BTC-1.ndjson')
        result = compact(self.root, proof, store, paths)
        self.assertEqual(result['aliases_verified'], 3)
        self.assertEqual(result['uncompressed_files_removed'], 2)
        self.assertEqual(result['unique_objects'], 1)
        self.assertTrue((self.root / paths[2]).exists())
        restore(self.root, store, paths[0])
        self.assertEqual(digest(self.root / paths[0]), expected)

    def test_lighter_zero_price_bankruptcy_transfer_is_audited_when_excluded(self):
        rows = [
            self.row('lighter_trades', 'message', 10, payload={
                'type': 'subscribed/trade', 'channel': 'trade:0',
                'trades': [{'trade_id': 1, 'market_id': 0, 'timestamp': self.t + 5,
                            'price': '1865.92', 'size': '0.1', 'is_maker_ask': True}],
            }),
            self.row('lighter_trades', 'message', 20, payload={
                'type': 'update/trade', 'channel': 'trade:0',
                'trades': [
                    {'trade_id': 2, 'market_id': 0, 'timestamp': self.t + 15,
                     'price': '0.00', 'size': '0.0102', 'is_maker_ask': False},
                    {'trade_id': 3, 'market_id': 0, 'timestamp': self.t + 16,
                     'price': '1865.79', 'size': '2.0', 'is_maker_ask': False},
                ],
            }),
            self.row('collector', 'end', 30),
        ]
        _, archive = self.capture(rows)
        # Default preserves raw zero-price print so unmodified callers still fail closed.
        raw_trades = [e for e in trade_events(archive, 'lighter', '0', 0) if e['kind'] == 'trade']
        self.assertEqual([t['price'] for t in raw_trades], ['0.00', '1865.79'])

        excluded = []
        filtered = [
            e for e in trade_events(archive, 'lighter', '0', 0, excluded_zero_price_transfers=excluded)
            if e['kind'] == 'trade'
        ]
        self.assertEqual([t['price'] for t in filtered], ['1865.79'])
        self.assertEqual(len(excluded), 1)
        self.assertEqual(excluded[0]['trade_id'], 2)
        self.assertEqual(excluded[0]['size'], '0.0102')

    def test_arcus_public_trades_convert_microseconds_and_track_online_state(self):
        rows = [
            self.row('arcus_trades', 'connected', 1, 'NVDA-USD'),
            self.row('arcus_trades', 'subscribed', 2, 'NVDA-USD', {'channel': 'trades', 'id': 'NVDA-USD'}),
            self.row('arcus_trades', 'message', 5, 'NVDA-USD', {
                'channel': 'trades',
                'id': 'NVDA-USD',
                'contents': [
                    {'marketDisplayName': 'NVDA-USD', 'marketId': 28, 'side': 'BUY',
                     'price': '160.26', 'size': '0.05', 'tradeId': '88', 'timestamp': (self.t + 4) * 1000 + 900},
                ],
            }),
            self.row('arcus_trades', 'disconnect', 8, 'NVDA-USD'),
            self.row('collector', 'end', 10),
        ]
        _, archive = self.capture(rows)
        events = list(trade_events(archive, 'arcus', 'NVDA-USD', 1))
        self.assertEqual(
            events,
            [
                {'kind': 'trade_feed', 'at_ms': self.t + 3, 'leg': 1, 'online': True},
                {'kind': 'trade', 'at_ms': self.t + 6, 'leg': 1, 'source_ms': self.t + 4,
                 'aggressor': 'buy', 'price': '160.26', 'contracts': '0.05'},
                {'kind': 'trade_feed', 'at_ms': self.t + 9, 'leg': 1, 'online': False},
            ],
        )

    def test_verified_stream_cache_matches_manifest_and_detects_tampering(self):
        rows = [
            self.row('arcus', 'message', 0, 'NVDA-USD', {
                'channel': 'l2Orderbook', 'type': 'subscribed', 'id': 'NVDA-USD',
                'contents': {'timestamp': self.t * 1000, 'bids': [['160.0', '1.0']], 'asks': [['160.1', '1.0']]},
            }),
            self.row('collector', 'end', 100),
        ]
        source, archive = self.capture(rows)
        meta = prepare_verified_stream(archive, raw_capture=source)
        self.assertEqual(meta['records'], 2)
        self.assertEqual(verify_stream_cache(archive), meta)
        zst = archive / 'verified_stream.ndjson.zst'
        zst.write_bytes(zst.read_bytes() + b'tampered')
        with self.assertRaisesRegex(ValueError, 'verified stream cache hash mismatch'):
            verify_stream_cache(archive)

    def test_ingest_mid_failure_cleans_staging_and_allows_clean_same_path_retry(self):
        dest = self.root / 'retry-archive'
        # Missing terminal collector/end footer fails after writing shard data.
        bad = self.root / 'bad.ndjson'
        bad.write_text(json.dumps(self.row('hyperliquid', 'connected', 0)) + '\n')
        with self.assertRaisesRegex(ValueError, 'incomplete'):
            ingest(bad, dest)
        self.assertFalse(os.path.lexists(dest))
        self.assertEqual([p.name for p in self.root.glob('.retry-archive.staging.*')], [])

        # Retrying the exact same destination path with a valid capture succeeds cleanly.
        good = self.root / 'good.ndjson'
        good.write_text(''.join(
            json.dumps(r) + '\n'
            for r in (self.row('hyperliquid', 'connected', 0), self.row('collector', 'end', 1))
        ))
        manifest = ingest(good, dest)
        self.assertEqual(manifest['records'], 2)
        self.assertEqual(b''.join(records(dest)), good.read_bytes())
        self.assertEqual([p.name for p in self.root.glob('.retry-archive.staging.*')], [])

    def test_ingest_refuses_preexisting_destination_and_handles_publish_race(self):
        good = self.root / 'good.ndjson'
        good.write_text(''.join(
            json.dumps(r) + '\n'
            for r in (self.row('hyperliquid', 'connected', 0), self.row('collector', 'end', 1))
        ))
        # Pre-existing completed archive is preserved untouched.
        existing = self.root / 'existing-archive'
        ingest(good, existing)
        sentinel = existing / 'manifest.json'
        before_bytes = sentinel.read_bytes()
        with self.assertRaises(FileExistsError):
            ingest(good, existing)
        self.assertEqual(sentinel.read_bytes(), before_bytes)
        self.assertEqual([p.name for p in self.root.glob('.existing-archive.staging.*')], [])

        # Pre-existing empty directory and broken symlink are also rejected without overwrite.
        empty_dir = self.root / 'empty-dir'
        empty_dir.mkdir()
        with self.assertRaises(FileExistsError):
            ingest(good, empty_dir)
        self.assertTrue(empty_dir.is_dir())
        self.assertEqual(list(empty_dir.iterdir()), [])

        broken_link = self.root / 'broken-link'
        broken_link.symlink_to(self.root / 'does-not-exist')
        with self.assertRaises(FileExistsError):
            ingest(good, broken_link)
        self.assertTrue(broken_link.is_symlink())

        # Destination appearing mid-staging fails closed at publish and removes ONLY staging.
        raced = self.root / 'raced-archive'
        orig_fsync_tree = archive_public_capture._fsync_tree_dirs

        def inject_race(path):
            orig_fsync_tree(path)
            raced.mkdir(mode=0o700)
            (raced / 'winner.txt').write_text('winner')

        archive_public_capture._fsync_tree_dirs = inject_race
        try:
            with self.assertRaises(FileExistsError):
                ingest(good, raced)
        finally:
            archive_public_capture._fsync_tree_dirs = orig_fsync_tree
        self.assertEqual((raced / 'winner.txt').read_text(), 'winner')
        self.assertEqual([p.name for p in self.root.glob('.raced-archive.staging.*')], [])

        # Concurrent callers targeting the same path: exactly one wins, zero staging leftovers.
        concurrent_dest = self.root / 'concurrent-archive'
        barrier = threading.Barrier(2)
        outcomes = []
        lock = threading.Lock()

        def worker():
            barrier.wait()
            try:
                manifest = ingest(good, concurrent_dest)
                result = ('ok', manifest['records'])
            except FileExistsError:
                result = ('exists', None)
            with lock:
                outcomes.append(result)

        threads = [threading.Thread(target=worker) for _ in range(2)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        self.assertEqual(sorted(outcomes), [('exists', None), ('ok', 2)])
        self.assertEqual(b''.join(records(concurrent_dest)), good.read_bytes())
        self.assertEqual([p.name for p in self.root.glob('.concurrent-archive.staging.*')], [])
