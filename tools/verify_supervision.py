"""Owner liveness under real SQLite locks and full encrypted point rechecks."""
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import json
import sqlite3
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from verify_owner import (call_json, check, http_get_json, make_producer_helpers,
                          owner_status, run_owner, wait_for)


def supervision(archive, owner):
    status = call_json(*archive, 'owner-status', '--supervision', timeout=3)[0]
    check(status['pid'] == owner.pid and status['supervision_only'] and
          'head' not in status and 'delivery_ready' not in status, status)
    return status


def exercise_locks(binary, work):
    root = work / 'a'
    archive = [binary, '--root', root]
    identity = call_json(*archive, 'init', '--account', 'test')[0]
    producer, observe, pins = make_producer_helpers(binary, work / 'q', work / 'row')
    send = [*producer, 'push', *pins(identity), '--once', '--', *archive, 'receive-stream', '--live']

    def push(i):
        observe('message', str(i), room='private-room', sender='private-sender',
                order=i, time=i, text='sensitiveword')
        check(call_json(*send)[0]['facts'] == 1, 'receipt missing')

    with run_owner(binary, root, '--web-port', '0', '--stall-after', '1') as (owner, _, logs):
        def states():
            return supervision(archive, owner)['supervision']

        port = wait_for(lambda: owner_status(archive, owner.pid)['web']['port'], 'web startup')
        wait_for(lambda: states()['projection']['state'] == 'idle', 'startup did not settle')
        time.sleep(1.2)
        idle = states()
        check(idle['writer']['state'] == idle['projection']['state'] == 'idle', idle)
        check(all(idle[k]['state'] == 'disabled' for k in ('inbox', 'scrub', 'protection', 'recheck')), idle)
        check(not any('stalled' in x for x in logs), logs)
        # The regular request must queue behind the writer; the side channel must not.
        with ThreadPoolExecutor(max_workers=2) as pool:
            db = sqlite3.connect(root / 'archive.db')
            try:
                db.execute('BEGIN IMMEDIATE')
                first = pool.submit(push, 1)
                wait_for(lambda: states()['writer']['state'] == 'running', 'writer not observed', interval=.03)
                regular = pool.submit(owner_status, archive, owner.pid)
                wait_for(lambda: states()['writer']['state'] == 'stalled', 'missing writer warning', limit=3)
                check(not regular.done() and not first.done(), 'writer lock was not held')
                wait_for(lambda: 'Owner component writer: stalled' in logs, 'stall not logged', limit=1)
            finally:
                db.close()
            first.result(timeout=10)
            check(regular.result(timeout=10)['head'] == 1, 'regular status skipped writer')
        wait_for(lambda: states()['projection']['watermark'] == 1, 'first cut missing')
        epoch = (root / 'catalog/current').read_text()
        db = sqlite3.connect(root / 'catalog' / epoch / 'catalog.db')
        try:
            db.execute('BEGIN IMMEDIATE')
            push(2)
            wait_for(lambda: states()['projection']['state'] == 'stalled', 'missing projection stall')
            push(3)
            s = states()
            p = s['projection']
            check((p['target'], p['watermark'], p['state']) == (3, 1, 'stalled'), p)
            check(owner_status(archive, owner.pid)['head'] == 3, 'projection held writer')
            wait_for(lambda: 'Owner component projection: stalled' in logs, 'projection stall not logged', limit=1)
            check(not any(x in json.dumps(s) for x in ('sensitiveword', 'private-room', 'private-sender')), s)
        finally:
            db.close()
        wait_for(lambda: states()['projection']['watermark'] == 3, 'no catch-up after unlock')
        check(http_get_json(port, 'search?text=sensitiveword')['total'] == 3, 'stale hit set')
        check('supervision' not in http_get_json(port, 'status'), 'private telemetry leaked to HTTP')
        for name in ('writer', 'projection'):
            wait_for(lambda: f'Owner component {name}: recovered' in logs, 'no recovery alert')
            check(logs.count(f'Owner component {name}: stalled') == 1, logs)
        check(states()['writer']['state'] == states()['projection']['state'] == 'idle', states())
    print('PASS: idle silence, blocked writer side channel, deduplicated stalls, independent intake and catch-up')


def exercise_drill(binary, work):
    root, repo, key = work / 'source', work / 'protected', work / 'key'
    archive = [binary, '--root', root]
    ident = call_json(*archive, 'init', '--account', 'test')[0]
    subprocess.run(['age-keygen', '-o', key], check=True, timeout=15, capture_output=True)
    sample = work / 'data'
    sample.write_bytes(b'original')
    call_json(*archive, 'put', sample)
    point = call_json(*archive, 'protect', repo, '--identity', key)[0]['point']

    def record(ttl):
        return call_json(*archive, 'drill-point', repo, point, '--identity', key, '--record',
                         '--domain', 'synthetic-domain', '--valid-seconds', str(ttl))[0]

    def flags(drill, interval=1):
        return ['--watch-drill', drill['drill_id'], '--watch-point', point, '--watch-repo', repo,
                '--watch-identity', key, '--recheck-interval', str(interval)]

    drill = record(300)
    call_json(*archive, 'owner', '--watch-drill', drill['drill_id'], ok=False, timeout=5)
    with run_owner(binary, root, *flags(drill)) as (owner, _, _):
        def probe():
            s = supervision(archive, owner)
            check(not any(v in json.dumps(s) for v in (point, str(key), str(repo), 'synthetic-domain')), s)
            r = s['drill_recheck']
            check(not r['authorizes_reclamation'] and not r['independent_domain_verified'], r)
            return r

        wait_for(lambda: probe()['state'] == 'verified', 'strict recheck failed')
        initial = probe()
        check(initial['last_verified_cut'] == 0 and initial['last_verified_originals'] == 1, initial)
        offline = work / 'offline'
        repo.rename(offline)
        wait_for(lambda: probe()['state'] == 'unverified', 'stale healthy result survived outage')
        check(not repo.exists(), 'reader created a replacement repository')
        producer, observe, pins = make_producer_helpers(binary, work / 'pq', work / 'message')
        observe('message', 'm', room='r', sender='p', order=1, time=1, text='still receiving')
        result = call_json(*producer, 'push', *pins(ident), '--once', '--', *archive, 'receive-stream', '--live')[0]
        check(result['facts'] == 1, result)
        offline.rename(repo)
        wait_for(lambda: probe()['state'] == 'verified', 'no recovery without new input')
        check(probe()['last_verified_ms'] > initial['last_verified_ms'], probe())
        member = next((repo / 'data').glob('*/*/*.age'))
        original = member.read_bytes()
        changed = original[:-1] + bytes([original[-1] ^ 1])
        member.write_bytes(changed)
        wait_for(lambda: probe()['state'] == 'unverified', 'equal-length damage missed')
        check(member.read_bytes() == changed, 'monitor repaired the repository')
        member.write_bytes(original)
        wait_for(lambda: probe()['state'] == 'verified', 'no fresh verification after repair')
        s = owner_status(archive, owner.pid)
        check(s['head'] == 2 and s['drill_recheck']['expires_ms'] == drill['expires_ms'], s)
        check(s['protection'] == 'disabled', 'read-only recheck enabled backup writes')
    # With both operations configured, a manual backup and the selected old
    # point share one lane. A newer root cannot silently replace the old pin.
    with run_owner(binary, root, *flags(drill), '--protection-repo', repo,
                   '--protection-identity', key) as (owner, _, _):
        newer = call_json(*archive, 'protect', '--live')[0]
        check(newer['cut'] == 2 and newer['point'] != point, newer)
        wait_for(lambda: probe()['state'] == 'verified', 'shared repository did not verify')
        check(probe()['last_verified_cut'] == 0, 'watch moved to newer cut')
        state = supervision(archive, owner)['supervision']
        check(state['protection']['last_success_ms'] is not None, state)
    # Reopening never trusts an earlier process's positive observation.
    call_json(*archive, 'revoke-drill', drill['drill_id'], '--reason', 'retired')
    with run_owner(binary, root, *flags(drill)) as (owner, _, _):
        wait_for(lambda: probe()['state'] == 'revoked', 'revoked evidence was reused')
        check(probe()['last_verified_ms'] is None, probe())
    short = record(4)
    with run_owner(binary, root, *flags(short, 300)) as (owner, _, _):
        wait_for(lambda: probe()['state'] == 'verified', 'short drill not verified', limit=3)
        wait_for(lambda: probe()['state'] == 'expired', 'expiry ignored until next scheduled check', limit=6)
        wait_for(lambda: supervision(archive, owner)['supervision']['recheck']['state'] == 'blocked', 'expiry not surfaced')
    print('PASS: strict pin, outage, live intake, byte damage, repair, restart, revocation and expiry')


if __name__ == '__main__':
    binary = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='wx-sv-') as tmp:
        exercise_locks(binary, Path(tmp))
        exercise_drill(binary, Path(tmp))
