"""Repeat synthetic inbox, query, restart and restore cycles. A smoke run is not a soak pass."""
import argparse
import json
from pathlib import Path
import sys
import tempfile
import time
import urllib.request

# Run with -I; import only this repository's test helper, never the scratch directory.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from verify_release import archive, check, server


def run(binary, seconds, interval, restart, check_views):
    started = time.monotonic()
    client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with tempfile.TemporaryDirectory(prefix='archive-soak-') as temp:
        root = Path(temp) / 'source'
        inbox = Path(temp) / 'inbox'
        inbox.mkdir()
        archive(binary, root, 'init', '--account', 'test')
        batches = drills = view_drills = 0
        worst = 0.0
        while True:
            with server(binary, root, inbox) as base:
                for _ in range(restart):
                    batches += 1
                    row = dict(account='test', uid=f'row-{batches}', producer='fixture',
                               generation='soak', stream='message', record=str(batches),
                               version=1, observed=batches * 1000,
                               payload=dict(room=f'r{batches % 32}', sender='test',
                                            time=batches, order=batches, text=f'meeting {batches}'))
                    part = inbox / 'pending.part'
                    part.write_text(json.dumps(row) + '\n', encoding='utf-8')
                    incoming = inbox / f'{batches}.jsonl'
                    start = time.monotonic()
                    part.rename(incoming)
                    while True:
                        with client.open(base + 'search?text=meeting', timeout=15) as response:
                            page = json.load(response)
                        elapsed = time.monotonic() - start
                        if page['total'] == batches:
                            break
                        check(elapsed < 30, 'index failed to catch up')
                        time.sleep(0.1)
                    check(sum(page['facets'].values()) == batches, 'facet total mismatch')
                    check(page['hits'][0]['root']['selected'] == row['uid'], 'incorrect latest hit')
                    worst = max(worst, elapsed)
                    incoming.unlink()  # Only this synthetic input, after receipt and query checks.
                    if time.monotonic() - started >= seconds:
                        break
                    time.sleep(max(0, interval - elapsed))
            with tempfile.TemporaryDirectory(dir=temp) as scratch:
                bundle = Path(scratch) / 'bundle'
                target = Path(scratch) / 'restored'
                archive(binary, root, 'backup', bundle)
                archive(binary, target, 'restore', bundle)
                result = archive(binary, target, 'search', 'meeting')
                check(result['hits'] == page['hits'] and result['facets'] == page['facets'],
                      'drill diverged from served results')
                drills += 1
            if check_views:
                # Keep the evolving archive separate from the media and room-scope probe.
                from verify_views import verify
                with tempfile.TemporaryDirectory(dir=temp) as probe:
                    verify(binary, Path(probe))
                view_drills += 1
            elapsed = time.monotonic() - started
            print(json.dumps(dict(elapsed_s=elapsed, batches=batches, drills=drills, view_drills=view_drills,
                                  worst_visible_s=worst, reached_72h=elapsed >= 72 * 3600)), flush=True)
            if elapsed >= seconds:
                return


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--seconds', type=int, required=True)
    parser.add_argument('--interval', type=int, default=30)
    parser.add_argument('--restart-every', type=int, default=120)
    parser.add_argument('--check-views', action='store_true',
                        help='After each restore, test live generation switching, SSE, restricted browsing and byte ranges')
    args = parser.parse_args()
    if min(args.seconds, args.interval, args.restart_every) < 1:
        parser.error('All time and count settings must be positive')
    run(args.binary.resolve(strict=True), args.seconds, args.interval, args.restart_every, args.check_views)
