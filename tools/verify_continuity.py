"""Synthetic owner continuity probes. Requires age-keygen, no account or network."""
import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import urllib.error

sys.path.insert(0, str(Path(__file__).resolve().parent))
from verify_owner import (call_json, check, http_get_bytes, http_get_json,
                          make_producer_helpers, owner_status, run_owner, wait_for)


def interrupted_input(archive, root, work):
    feed = work / 'feed'
    os.mkfifo(feed)
    # Keep a writer open without relying on an unbounded blocking FIFO open.
    pipe = os.open(feed, os.O_RDWR | os.O_NONBLOCK)
    proc = subprocess.Popen([*archive, 'put', feed], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        prefix = b'interrupted archive input' * 4096
        end = time.monotonic() + 10
        sent = 0
        while sent < len(prefix):
            check(proc.poll() is None and time.monotonic() < end, 'put not reading')
            try:
                sent += os.write(pipe, prefix[sent:sent + 4096])
            except BlockingIOError:
                time.sleep(.01)
        wait_for(lambda: any(p.stat().st_size for p in (root / 'pending').glob('*.tmp')),
                 'no pending bytes')
    finally:
        if proc.poll() is None:
            proc.kill()
        output, _ = proc.communicate(timeout=10)
        os.close(pipe)
    check(proc.returncode < 0 and not output, 'interrupted put unexpectedly published')
    pending, = (root / 'pending').glob('*.tmp')
    data = pending.read_bytes()
    check(data and prefix.startswith(data), 'unexpected scratch contents')
    return data


def verify(binary, work):
    root, repo, key = work / 'a', work / 'backup', work / 'identity'
    archive = [binary, '--root', root]
    identity = call_json(*archive, 'init', '--account', 'test')[0]
    producer, observe, pins = make_producer_helpers(binary, work / 'q', work / 'row')
    send = [*producer, 'push', *pins(identity), '--once', '--', *archive, 'receive-stream']
    options = ['--protection-repo', repo, '--protection-identity', key]
    subprocess.run(['age-keygen', '-o', key], check=True, capture_output=True, timeout=15)
    live = [*archive, 'protect', '--live']
    obstacle = root / 'protect.sock'
    obstacle.mkdir()
    with run_owner(binary, root, *options) as (owner, _, _):
        def status():
            return owner_status(archive, owner.pid)['live_protection']

        wait_for(lambda: status()['state'] == 'unavailable', 'missing listener failure')
        check(obstacle.is_dir(), 'unowned obstacle changed')
        first = observe('message', 'm', room='r', sender='p', time=1, order=1, text='first')
        check(call_json(*send, '--live')[0]['facts'] == 1, 'listener blocked intake')
        obstacle.rename(work / 'aside')
        wait_for(lambda: status()['listening'], 'listener did not recover')
        check(status()['listener_failures'] > 0, status())
        strict = call_json(*live)[0]
        check(strict['complete'] and strict['cut'] == 1, strict)
    handle = call_json(*archive, 'fact', first)[0]['anchor']
    observe('attachment', 'missing', target=handle, room='r', slot='x', role='original',
            media_kind='file', hash='a' * 64)
    call_json(*send)
    partial = interrupted_input(archive, root, work)
    with run_owner(binary, root, *options) as (owner, _, _):
        report = owner_status(archive, owner.pid)
        check(report['pending_installs'] == report['object_revision'] == 0, report)
        saved, = (root / 'suspect').glob('unsealed-*')
        check(saved.read_bytes() == partial, 'lost interrupted bytes')
        observe('message', 'm2', room='r', sender='p', time=2, order=2, text='after')
        call_json(*send, '--live')
        call_json(*live, ok=False)
        salvage = call_json(*live, '--salvage')[0]
        check(salvage['cut'] == 3 and salvage['gaps']['missing_objects'] == 1, salvage)
        # An unknown file without an intent is never automatically adopted or isolated.
        unknown = root / 'pending' / 'foreign.tmp'
        unknown.write_bytes(b'unowned')
        call_json(*live, '--salvage', ok=False)
        check(status()['history']['failure'] == 'custody', status())
    with run_owner(binary, root, *options) as (owner, _, _):
        r = status()
        check(r['listening'] and r['state'] == 'failed' and not r['history_error'], r)
        h = r['history']
        check(h['failure'] == 'custody' and h['consecutive_failures'] == 1, h)
        check(h['last_strict']['manifest_id'] == strict['manifest_id'] and
              h['last_salvage']['manifest_id'] == salvage['manifest_id'], h)
        check(unknown.read_bytes() == b'unowned' and saved.read_bytes() == partial, 'evidence lost')
        unknown.rename(work / 'foreign-preserved')
        call_json(*live, '--salvage')
        check(status()['history']['consecutive_failures'] == 0, status())
    report = call_json(*archive, 'custody')[0]
    check(report['interrupted_inputs'] == 1 and report['interrupted_bytes'] == len(partial), report)
    check(call_json(*archive, 'verify-point', repo, strict['point'], '--identity', key)[0]['cut'] == 1,
          'lost original strict point')
    print('PASS: live listener recovery, preserved interrupted input, strict/salvage history and unresolved custody')

    # A source scan can advance independently of the observations in the same range.
    scan = dict(generation='two', source_namespace='fixture', schema_version='v1',
                relation='message', range_start='1', range_end='9', policy_version='p',
                detect_replacement=False, cursor_value='9', records=[], coverage_state='partial')
    path = work / 'scan'
    with run_owner(binary, root, '--web-port', '0') as (owner, _, _):
        port = wait_for(lambda: owner_status(archive, owner.pid)['web']['port'], 'missing Web')
        for stage in ('partial', 'complete'):
            scan['coverage_state'] = stage
            path.write_text(json.dumps(scan))
            call_json(*producer, 'inventory', path)
            progress = call_json(*send, '--live')[0]
            check(progress['facts'] == 0 and progress['coverage'] == 1, progress)
            wait_for(lambda: owner_status(archive, owner.pid)['web']['consumed'] == (4 if stage == 'partial' else 5), 'coverage not projected')
            ranges = http_get_json(port, 'coverage')['declared_ranges']
            check(len(ranges) == 1 and ranges[0]['range']['state'] == stage, ranges)
        check(call_json(*producer, 'status')[0]['pending_coverage'] == 0, 'range not acknowledged')
    print('PASS: range-only live delivery, partial to complete without a new message')

    source = work / 'media'
    source.write_bytes(b'bar')
    digest = call_json(*archive, 'put', source)[0]['hash']
    item = observe('attachment', 'file', room='r', target=handle, slot='f', role='original',
                   media_kind='file', hash=digest)
    call_json(*send)
    call_json(*producer, 'stage', item, source)
    with run_owner(binary, root, '--web-port', '0') as (owner, _, _):
        port = wait_for(lambda: owner_status(archive, owner.pid)['web']['port'], 'missing Web')
        before = http_get_json(port, 'status')
        url = f'media/{handle}/{digest}'
        check(http_get_bytes(port, url) == b'bar', 'healthy media unavailable')
        (root / 'objects' / digest[:2] / digest).write_bytes(b'foo')
        call_json(*send, '--live', ok=False)
        wait_for(lambda: http_get_json(port, 'status')['media_revision'] > before['media_revision'],
                 'no media refresh on damage')
        s = owner_status(archive, owner.pid)
        check(s['last_receipt_ms'] is None and s['scrub']['quarantined'] == 1, s)
        try:
            http_get_bytes(port, url)
        except urllib.error.HTTPError as e:
            check(e.code == 404, e)
        else:
            raise RuntimeError('damaged bytes served')
    print('PASS: damage-only refresh without a false receipt')
    previous = call_json(*archive, 'generations')[0]
    check(previous['count'] == 1 and previous['active']['logical_bytes'] > 0, previous)
    cap = ['--max-generations', '2']
    new = call_json(*archive, 'rebuild', *cap)[0]
    check(previous['current'] != new['epoch'], new)
    current = call_json(*archive, 'generations')[0]
    check(current['count'] == 2 and current['other']['logical_bytes'] > 0, current)
    refused = call_json(*archive, 'rebuild', *cap, ok=False)
    check(b'generation limit' in refused.stderr, refused.stderr)
    with run_owner(binary, root, '--web-port', '0', *cap) as (owner, _, _):
        port = wait_for(lambda: owner_status(archive, owner.pid)['web']['port'], 'missing Web')
        owner.send_signal(signal.SIGHUP)
        wait_for(lambda: http_get_json(port, 'status')['rebuild_failed'], 'unbounded rebuild')
        check(http_get_json(port, 'status')['epoch'] == new['epoch'], 'active generation changed')
        observe('message', 'm3', room='r', sender='p', time=3, order=3, text='stillsearchable')
        call_json(*send, '--live')
        wait_for(lambda: http_get_json(port, 'search?text=stillsearchable')['total'] == 1,
                 'refusal blocked subsequent indexing')
        lag = owner_status(archive, owner.pid)['since_live_strict']
        check(lag['facts'] == 6 and lag['originals'] == 1, lag)
    check(call_json(*archive, 'generations')[0]['count'] == 2, 'extra generation created')
    print('PASS: CLI and online generation cap, retained old generation, intake and search progress')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='wx-c-') as tmp:
        verify(args.binary.resolve(strict=True), Path(tmp))
