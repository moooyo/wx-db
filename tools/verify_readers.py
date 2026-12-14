"""Concurrent read-cut checks and optional real-time passive checkpoint probe."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import signal
import sqlite3
import sys
import tempfile
import time
import urllib.error

sys.path.insert(0, str(Path(__file__).resolve().parent))
from verify_owner import (call_json, check, http_get_json, make_producer_helpers,
                          owner_status, run_owner, wait_for)


def verify(binary, work, monitor_wal):
    root = work / 'archive'
    cmd = [binary, '--root', root]
    identity = call_json(*cmd, 'init', '--account', 'test')[0]
    producer, observe, pins = make_producer_helpers(binary, work / 'queue', work / 'row')
    send = [*producer, 'push', *pins(identity), '--once', '--', *cmd, 'receive-stream', '--live']

    with run_owner(binary, root, '--web-port', '0') as (owner, _, _):
        def status():
            return owner_status(cmd, owner.pid)

        port = wait_for(lambda: status()['web']['port'], 'missing local browser')

        def push(n):
            observe('message', f'm{n}', room=f'r{n % 3}', sender=f'person{n}',
                    order=n, time=n, text=f'snapshotword item{n}')
            result = call_json(*send)[0]
            check(result['facts'] == 1 and not result['rejected_facts'], result)

        def ready(n):
            s = status()
            return s['head'] == s['web']['consumed'] == n and s['web']['search_ready']

        push(1)
        wait_for(lambda: ready(1), 'initial projection')
        first = http_get_json(port, 'status')
        check(first['readers']['active'] == 0, first)

        def page():
            result = http_get_json(port, 'search?text=snapshotword&limit=30')
            n = result['archive_cut']
            check(n == result['total'] == sum(result['facets'].values()) == len(result['hits']), result)
            check([hit['root']['message']['order'] for hit in result['hits']] == list(range(n, 0, -1)), result)
            check(all(h['evidence'][0]['text'] == h['root']['message']['text'] for h in result['hits']), result)
            expected = {f'r{r}': sum(i % 3 == r for i in range(1, n + 1)) for r in range(3)}
            check(result['facets'] == {r: k for r, k in expected.items() if k}, result)
            return result

        def queries():
            samples = 0
            end = time.monotonic() + 30
            while time.monotonic() < end:
                result = page()
                samples += 1
                if result['total'] == 15:
                    return samples
                time.sleep(.02)
            raise RuntimeError('reader never caught up')

        def reports():
            samples = 0
            end = time.monotonic() + 30
            while time.monotonic() < end:
                r = http_get_json(port, 'coverage')
                check(1 <= r['archive_cut'] <= 15 and r['current_placements'] == 0, r)
                samples += 1
                if r['archive_cut'] == 15:
                    return samples
                time.sleep(.04)
            raise RuntimeError('coverage never caught up')

        push(2)
        wait_for(lambda: ready(2), 'second projection')
        old = http_get_json(port, 'search?text=snapshotword&limit=1')['next_cursor']
        with ThreadPoolExecutor(max_workers=4) as pool:
            readers = [pool.submit(queries) for _ in range(3)]
            report = pool.submit(reports)
            for n in range(3, 16):
                if n == 6:
                    owner.send_signal(signal.SIGHUP)
                push(n)
                check(all(not f.done() or f.exception() is None for f in readers + [report]),
                      'reader failed while receiving facts')
            hits = sum(f.result(timeout=35) for f in readers)
            scans = report.result(timeout=35)
        wait_for(lambda: http_get_json(port, 'status')['epoch'] != first['epoch'], 'no epoch switch')
        check(page()['total'] == 15, 'lost results after generation switch')
        try:
            http_get_json(port, 'search?text=snapshotword&limit=1&cursor=' + old)
        except urllib.error.HTTPError as exc:
            check(exc.code == 400, exc)
        else:
            raise RuntimeError('stale cursor accepted')
        stats = status()['web']['readers']
        check(stats['active'] == 0 and stats['oldest_ms'] is None and not stats['expired'], stats)
        check(stats['completed'] >= hits + scans, stats)
        print(f'PASS: {hits} matched pages, {scans} coverage reads, live SIGHUP, fresh cut and revoked cursor', flush=True)
        if monitor_wal:
            verify_wal(root, status, ready, push)


def verify_wal(root, status, ready, push):
    # Hold real, separate read-only transactions past a sampling interval. The
    # public API must surface lag without a read request forcing a checkpoint.
    epoch = (root / 'catalog/current').read_text()
    handles = []
    try:
        for db in (root / 'archive.db', root / 'catalog' / epoch / 'catalog.db'):
            conn = sqlite3.connect(db.resolve().as_uri() + '?mode=ro', uri=True)
            handles.append(conn)
            conn.execute('BEGIN')
            conn.execute('SELECT count(*) FROM sqlite_schema').fetchone()
        push(16)
        wait_for(lambda: ready(16), 'commit blocked behind readers')

        def observed(pending):
            s = status()
            check(not s['archive_wal_failed'] and not s['web']['catalog_wal_failed'], s)
            pair = s['archive_wal'], s['web']['catalog_wal']
            if all(v and (v['pending_frames'] > 0) == pending for v in pair):
                for v in pair:
                    check(v['pending_frames'] == v['log_frames'] - v['checkpointed_frames'], pair)
                return pair
            return None

        blocked = wait_for(lambda: observed(True), 'missing WAL lag sample', limit=45, interval=.5)
        print('Pinned WAL frame counts:', [s['pending_frames'] for s in blocked], flush=True)
    finally:
        for conn in handles:
            conn.close()
    cleared = wait_for(lambda: observed(False), 'idle WAL backlog did not clear', limit=45, interval=.5)
    check(all(y['sampled_ms'] > x['sampled_ms'] for x, y in zip(blocked, cleared)), cleared)
    check(ready(16), 'sampling changed the archive cut')
    print('PASS: both WALs caught up without new input')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--wal', action='store_true', help='Also exercise two 30-second checkpoint intervals')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='wx-r-') as tmp:
        verify(args.binary.resolve(strict=True), Path(tmp), args.wal)
