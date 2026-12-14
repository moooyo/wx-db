"""Black-box synthetic checks for the independent archive owner process."""
import argparse
from contextlib import contextmanager
import hashlib
import json
from pathlib import Path
import selectors
import shutil
import sqlite3
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

RESERVE_MAX = 9223372036854775807
VALID_WEB_STATES = ('disabled', 'starting', 'ready', 'retrying', 'degraded', 'unavailable')
VALID_SPACE_STATES = ('normal', 'elevated', 'pressure', 'critical', 'exhausted', 'recovering')
OWNER_SOCKETS = ('owner.sock', 'delivery.sock', 'protect.sock')


def check(ok, detail):
    if not ok:
        raise RuntimeError(detail)


def call_json(*cmd, ok=True, timeout=30):
    result = subprocess.run(cmd, capture_output=True, timeout=timeout)
    if not ok:
        check(result.returncode != 0, f'expected failure: {cmd}')
        return result
    check(result.returncode == 0, f'{cmd} failed: {result.stderr.decode(errors="replace")}')
    return [json.loads(line) for line in result.stdout.splitlines() if line.strip()]


def wait_for(predicate, detail, limit=20.0, interval=0.1):
    until = time.monotonic() + limit
    while time.monotonic() < until:
        value = predicate()
        if value:
            return value
        time.sleep(interval)
    raise RuntimeError(detail)


def validate_owner_status(status, expected_pid=None):
    check(isinstance(status, dict), status)
    check(isinstance(status.get('pid'), int) and status['pid'] > 0, status)
    if expected_pid is not None:
        check(status['pid'] == expected_pid, (status['pid'], expected_pid))
    check(isinstance(status.get('head'), int) and status['head'] >= 0, status)
    check(isinstance(status.get('object_revision'), int) and status['object_revision'] >= 0, status)
    check(status.get('delivery_ready') is True, status)
    web = status.get('web')
    check(isinstance(web, dict), status)
    check(web.get('state') in VALID_WEB_STATES, status)
    port = web.get('port')
    check(port is None or (isinstance(port, int) and port > 0), status)
    space = status.get('space')
    check(isinstance(space, dict), status)
    check(space.get('state') in VALID_SPACE_STATES, status)
    check(isinstance(space.get('available_bytes'), int) and space['available_bytes'] >= 0, status)
    check(isinstance(space.get('reserve_bytes'), int) and space['reserve_bytes'] >= 0, status)
    check(isinstance(status.get('scrub'), dict), status)
    return status


def owner_status(archive, expected_pid=None):
    return validate_owner_status(call_json(*archive, 'owner-status')[0], expected_pid=expected_pid)


def check_socket_mode(path):
    check(path.exists(), f'missing socket: {path}')
    mode = path.stat().st_mode & 0o777
    check(mode == 0o600, f'unexpected socket mode {oct(mode)} for {path}')


def http_get_json(port, path):
    client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with client.open(f'http://127.0.0.1:{port}/{path}', timeout=10) as response:
        return json.load(response)


def http_get_bytes(port, path):
    client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with client.open(f'http://127.0.0.1:{port}/{path}', timeout=10) as response:
        return response.read()


@contextmanager
def run_owner(binary, root, *extra_args, stop_signal=signal.SIGTERM):
    proc = subprocess.Popen(
        [binary, '--root', root, 'owner', *extra_args],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
    )
    stderr_lines = []
    drain = None
    succeeded = False
    try:
        with selectors.DefaultSelector() as sel:
            sel.register(proc.stderr, selectors.EVENT_READ)
            check(sel.select(20), 'owner startup timeout')
        first_line = proc.stderr.readline()
        check(first_line, f'owner exited before ready (rc={proc.poll()})')
        first_line = first_line.strip()
        stderr_lines.append(first_line)
        check(first_line.startswith('Archive owner ready'), f'unexpected ready line: {first_line!r}')

        def _drain():
            for line in proc.stderr:
                stderr_lines.append(line.rstrip('\n'))

        drain = threading.Thread(target=_drain, daemon=True)
        drain.start()
        yield proc, first_line, stderr_lines
        succeeded = True
    finally:
        if proc.poll() is None:
            proc.send_signal(stop_signal)
            try:
                proc.wait(timeout=15)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
                if succeeded:
                    raise RuntimeError(f'owner did not stop on {stop_signal}: {stderr_lines}')
        if drain is not None:
            drain.join(timeout=2)
        if proc.stderr is not None:
            proc.stderr.close()
    check(proc.returncode == 0, f'owner exited with {proc.returncode}: {stderr_lines}')
    for sock_name in OWNER_SOCKETS:
        check(not (root / sock_name).exists(), f'stale socket after exit: {sock_name}')


def make_producer_helpers(binary, queue, snapshot):
    producer = [binary, '--root', queue, 'producer', '--account', 'test', '--producer', 'mac']

    def observe(stream, record, **fields):
        row = dict(generation='one', stream=stream, record=record, payload=fields)
        snapshot.write_text(json.dumps(row) + '\n', encoding='utf-8')
        call_json(*producer, 'observe', snapshot)
        return call_json(*producer, 'head', 'one', stream, record)[0]['last_observation_uid']

    def pins(identity):
        return ['--destination', identity['uid'], '--incarnation', identity['incarnation']]

    return producer, observe, pins


def verify_headless_owner(binary, work):
    """Headless owner (no Web): delivery --live, inbox, protect --live, periodic scrub,
    exclusive writer enforcement, socket permissions, and clean SIGTERM shutdown."""
    root = work / 'h-v'
    queue = work / 'h-q'
    inbox = work / 'h-in'
    repo = work / 'h-repo'
    identity = work / 'h-id'
    snapshot = work / 'h-rows.jsonl'
    inbox.mkdir()

    res = subprocess.run(['age-keygen', '-o', identity], capture_output=True, timeout=20)
    check(res.returncode == 0, f'age-keygen failed: {res.stderr.decode(errors="replace")}')

    archive = [binary, '--root', root]
    ident = call_json(*archive, 'init', '--account', 'test')[0]
    producer, observe, pins = make_producer_helpers(binary, queue, snapshot)
    push = [*producer, 'push', *pins(ident)]
    live = ['--', *archive, 'receive-stream', '--live']
    offline = ['--', *archive, 'receive-stream']

    blob = work / 'h-blob.bin'
    blob_bytes = b'headless-owner-original-payload-' * 16
    blob.write_bytes(blob_bytes)
    digest = hashlib.sha256(blob_bytes).hexdigest()

    # Seed one message offline to obtain a valid anchor handle for live attachment delivery.
    seed_uid = observe('message', 'm0', room='r', sender='p', time=1, order=1, text='headless-seed')
    call_json(*push, '--once', *offline)
    handle = call_json(*archive, 'fact', seed_uid)[0]['anchor']

    # owner-status must fail when no owner is running.
    call_json(*archive, 'owner-status', ok=False)

    with run_owner(
        binary,
        root,
        '--inbox',
        inbox,
        '--scrub-interval',
        '1',
        '--protection-repo',
        repo,
        '--protection-identity',
        identity,
        stop_signal=signal.SIGTERM,
    ) as (proc, _ready, _logs):
        st = owner_status(archive, expected_pid=proc.pid)
        check(st['head'] == 1 and st['object_revision'] == 0, st)
        check(st['web']['state'] == 'disabled' and st['web']['port'] is None, st)
        for sock_name in OWNER_SOCKETS:
            check_socket_mode(root / sock_name)
        check(not (root / 'catalog').exists() and not (root / 'indexes').exists(), 'headless projections')

        # Exclusive writer: second owner, direct offline import, and non-live receive-stream must fail.
        second = subprocess.run([*archive, 'owner'], capture_output=True, timeout=15)
        check(second.returncode != 0, 'second owner unexpectedly succeeded')
        check(owner_status(archive, expected_pid=proc.pid)['pid'] == proc.pid, 'owner disturbed')

        direct_file = work / 'h-direct.jsonl'
        direct_row = dict(
            uid='direct-blocked',
            account='test',
            producer='direct',
            generation='one',
            stream='message',
            record='blocked',
            version=1,
            observed=1,
            payload=dict(room='r', sender='p', time=1, order=1, text='blocked'),
        )
        direct_file.write_text(json.dumps(direct_row) + '\n', encoding='utf-8')
        call_json(*archive, 'import', direct_file, ok=False)

        observe('message', 'm1', room='r', sender='p', time=2, order=2, text='headless-live')
        call_json(*push, '--once', *offline, ok=False)

        # Live delivery without Web: fact first, then staged original.
        call_json(*push, '--once', *live)
        st = owner_status(archive, expected_pid=proc.pid)
        check(st['head'] == 2, st)

        att_uid = observe(
            'attachment',
            'a1',
            target=handle,
            slot='s1',
            room='r',
            role='original',
            media_kind='file',
            hash=digest,
        )
        call_json(*producer, 'stage', att_uid, blob)
        rounds = call_json(*push, *live)
        check(sum(r['verified'] for r in rounds) == 1, rounds)
        st = owner_status(archive, expected_pid=proc.pid)
        check(st['head'] == 3 and st['object_revision'] > 0, st)
        pstat = call_json(*producer, 'status')[0]
        check(pstat['pending_items'] == 0 and pstat['pending_objects'] == 0, pstat)

        # Inbox ingestion without Web.
        inbox_row = dict(
            uid='inbox-headless',
            account='test',
            producer='inbox',
            generation='one',
            stream='message',
            record='in1',
            version=1,
            observed=3,
            payload=dict(room='r', sender='p', time=3, order=3, text='headless-inbox'),
        )
        part = inbox / 'one.part'
        part.write_text(json.dumps(inbox_row) + '\n', encoding='utf-8')
        part.rename(inbox / 'one.jsonl')
        wait_for(lambda: owner_status(archive, expected_pid=proc.pid)['head'] == 4,
                 'headless owner did not ingest inbox message')

        # Live encrypted protection without Web.
        point = call_json(*archive, 'protect', '--live', timeout=90)[0]
        check(point['cut'] == 4 and point['new_objects'] == 1, point)
        health = owner_status(archive)
        check(health['protection'] == 'succeeded' and health['space']['in_flight_bytes'] == 0, health)
        check(not (root / 'catalog').exists() and not (root / 'indexes').exists(), 'unrequested projections')
        call_json(binary, 'verify-point', repo, point['point'], '--identity', identity, timeout=60)

        # Periodic scrub (--scrub-interval 1): corrupt the stored original on disk and verify
        # the background scrub ticks and records quarantine without manual intervention.
        obj_path = root / 'objects' / digest[:2] / digest
        check(obj_path.is_file(), f'missing stored object at {obj_path}')
        obj_path.write_bytes(bytes([blob_bytes[0] ^ 0xFF]) + blob_bytes[1:])
        wait_for(lambda: owner_status(archive, proc.pid)['scrub']['quarantined'] == 1,
                 'periodic scrub did not isolate equal-sized damage', limit=12)

    # After clean SIGTERM exit, owner-status must fail and periodic scrub quarantine must persist.
    call_json(*archive, 'owner-status', ok=False)
    offline_status = call_json(*archive, 'status')[0]
    check(offline_status['head'] == 4, offline_status)
    check(offline_status['quarantined_objects'] == 1, offline_status)
    call_json(*archive, 'object', digest, ok=False)
    check(call_json(*archive, 'search', 'headless-live')[0]['total'] == 1, 'live fact lost')
    check(call_json(*archive, 'search', 'headless-inbox')[0]['total'] == 1, 'inbox fact lost')


def verify_catalog_fault_and_recovery(binary, work):
    """Corrupted or directory-occupied catalog/current pointer does not block owner startup
    or live delivery; removing the directory obstacle auto-recovers Web so already-delivered
    messages become searchable without rewriting."""
    root = work / 'c-v'
    queue = work / 'c-q'
    snapshot = work / 'c-rows.jsonl'
    archive = [binary, '--root', root]
    ident = call_json(*archive, 'init', '--account', 'test')[0]
    producer, observe, pins = make_producer_helpers(binary, queue, snapshot)
    push = [*producer, 'push', *pins(ident)]
    live = ['--', *archive, 'receive-stream', '--live']

    # Seed one message before creating the catalog obstruction.
    observe('message', 'm0', room='r', sender='p', time=1, order=1, text='seed-message')
    call_json(*push, '--once', '--', *archive, 'receive-stream')

    # Phase 1: corrupt root/catalog/current with invalid UTF-8 bytes.
    cat_dir = root / 'catalog'
    cat_dir.mkdir(exist_ok=True)
    pointer = cat_dir / 'current'
    pointer.write_bytes(b'\xffcorrupt-catalog-pointer')

    with run_owner(binary, root, '--web-port', '0', stop_signal=signal.SIGINT) as (proc, _ready, _logs):
        st = owner_status(archive, expected_pid=proc.pid)
        head_before = st['head']
        observe('message', 'm1', room='r', sender='p', time=2, order=2, text='corrupt-pointer-delivered')
        call_json(*push, '--once', *live)
        st = owner_status(archive, expected_pid=proc.pid)
        check(st['head'] == head_before + 1, st)
        check(call_json(*producer, 'status')[0]['pending_items'] == 0, 'm1 not acknowledged')

    # Phase 2: occupy root/catalog/current with a non-empty directory obstacle.
    if pointer.is_dir():
        shutil.rmtree(pointer)
    elif pointer.exists():
        pointer.unlink()
    pointer.mkdir(parents=True)
    (pointer / 'obstacle').write_bytes(b'block')

    with run_owner(binary, root, '--web-port', '0', stop_signal=signal.SIGTERM) as (proc, _ready, _logs):
        wait_for(
            lambda: (
                owner_status(archive, expected_pid=proc.pid)['web']['state'] == 'retrying'
                and owner_status(archive, expected_pid=proc.pid)['web']['port'] is None
            ),
            'web did not enter retrying state on catalog/current directory obstacle',
        )
        head_before = owner_status(archive, expected_pid=proc.pid)['head']

        observe('message', 'm2', room='r', sender='p', time=3, order=3, text='catalog-obstacle-delivered')
        call_json(*push, '--once', *live)
        st = owner_status(archive, expected_pid=proc.pid)
        check(st['head'] == head_before + 1, st)
        check(st['web']['state'] == 'retrying' and st['web']['port'] is None, st)
        check(call_json(*producer, 'status')[0]['pending_items'] == 0, 'm2 not acknowledged')

        # Remove the directory obstacle without writing any new facts or sending signals.
        shutil.rmtree(pointer)
        recovered = wait_for(
            lambda: (
                owner_status(archive, expected_pid=proc.pid)
                if owner_status(archive, expected_pid=proc.pid)['web']['state'] == 'ready'
                else None
            ),
            'web did not auto-recover after removing catalog/current obstacle',
            limit=25.0,
        )
        port = recovered['web']['port']
        check(isinstance(port, int) and port > 0, recovered)
        check(http_get_json(port, 'search?text=catalog-obstacle-delivered')['total'] == 1,
              'message delivered during catalog obstacle not searchable after recovery')
        check(http_get_json(port, 'search?text=corrupt-pointer-delivered')['total'] == 1,
              'message delivered under corrupt pointer not searchable after recovery')
        check(http_get_json(port, 'status')['archive_head'] == recovered['head'],
              'web archive_head drifted from owner head')


def verify_http_port_conflict_and_recovery(binary, work):
    """Occupied --web-port does not block owner startup or live delivery; releasing the port
    auto-recovers Web on that exact port so already-delivered messages are searchable."""
    root = work / 'p-v'
    queue = work / 'p-q'
    snapshot = work / 'p-rows.jsonl'
    archive = [binary, '--root', root]
    ident = call_json(*archive, 'init', '--account', 'test')[0]
    producer, observe, pins = make_producer_helpers(binary, queue, snapshot)
    push = [*producer, 'push', *pins(ident)]
    live = ['--', *archive, 'receive-stream', '--live']

    blocker = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        blocker.bind(('127.0.0.1', 0))
        blocker.listen(1)
        busy_port = blocker.getsockname()[1]

        with run_owner(
            binary, root, '--web-port', str(busy_port), stop_signal=signal.SIGINT
        ) as (proc, _ready, _logs):
            wait_for(
                lambda: (
                    owner_status(archive, expected_pid=proc.pid)['web']['state'] == 'retrying'
                    and owner_status(archive, expected_pid=proc.pid)['web']['port'] is None
                ),
                'web did not enter retrying state on occupied HTTP port',
            )
            head_before = owner_status(archive, expected_pid=proc.pid)['head']

            observe('message', 'm1', room='r', sender='p', time=1, order=1, text='port-conflict-delivered')
            call_json(*push, '--once', *live)
            st = owner_status(archive, expected_pid=proc.pid)
            check(st['head'] == head_before + 1, st)
            check(st['web']['state'] == 'retrying' and st['web']['port'] is None, st)
            check(call_json(*producer, 'status')[0]['pending_items'] == 0, 'message not acknowledged')

            # Free the port without writing any new facts or sending signals.
            blocker.close()
            recovered = wait_for(
                lambda: (
                    owner_status(archive, expected_pid=proc.pid)
                    if owner_status(archive, expected_pid=proc.pid)['web']['state'] == 'ready'
                    else None
                ),
                'web did not auto-recover after freeing occupied HTTP port',
                limit=25.0,
            )
            check(recovered['web']['port'] == busy_port, recovered)
            check(http_get_json(busy_port, 'search?text=port-conflict-delivered')['total'] == 1,
                  'message delivered during port conflict not searchable after recovery')
    finally:
        blocker.close()


def verify_low_space_guard_and_resume(binary, work):
    """Simulated low space via --reserve-bytes i64::MAX rejects facts and large-file resume,
    preserves unconfirmed producer obligations and the existing 4 MiB upload prefix without
    fake acks or permanent rejections, and resumes cleanly after a normal owner restart."""
    root = work / 's-v'
    queue = work / 's-q'
    snapshot = work / 's-rows.jsonl'
    archive = [binary, '--root', root]
    ident = call_json(*archive, 'init', '--account', 'test')[0]
    producer, observe, pins = make_producer_helpers(binary, queue, snapshot)
    push = [*producer, 'push', *pins(ident)]
    offline = ['--', *archive, 'receive-stream']
    live = ['--', *archive, 'receive-stream', '--live']

    # Seed one message and upload the first 4 MiB chunk of a larger original under normal space.
    m1_uid = observe('message', 'm1', room='r', sender='p', time=1, order=1, text='before-low-space')
    call_json(*push, '--once', *offline)
    handle = call_json(*archive, 'fact', m1_uid)[0]['anchor']

    chunk = 4 * 1024 * 1024
    tail = b'tail-after-space-recovery'
    data = bytes(range(256)) * (chunk // 256) + tail
    digest = hashlib.sha256(data).hexdigest()
    payload = work / 's-large.bin'
    payload.write_bytes(data)

    att_uid = observe(
        'attachment',
        'big',
        target=handle,
        slot='big',
        room='r',
        role='original',
        media_kind='file',
        hash=digest,
    )
    call_json(*producer, 'stage', att_uid, payload)
    payload.unlink()

    first = call_json(*push, '--once', *offline)[0]
    check(first['sent_bytes'] == chunk and first['verified'] == 0, first)
    pstat = call_json(*producer, 'status')[0]
    check(pstat['pending_items'] == 0 and pstat['pending_objects'] == 1, pstat)

    # Start owner with maximum reserve bytes (never fills disk).
    key, repo = work / 'capacity-key', work / 'capacity-repo'
    subprocess.run(['age-keygen', '-o', key], check=True, capture_output=True, timeout=20)
    with run_owner(
        binary, root, '--reserve-bytes', str(RESERVE_MAX), '--protection-repo', repo,
        '--protection-identity', key, stop_signal=signal.SIGTERM
    ) as (proc, _ready, _logs):
        st = owner_status(archive, expected_pid=proc.pid)
        check(st['space']['reserve_bytes'] == RESERVE_MAX, st)
        check(st['space']['state'] in ('critical', 'exhausted'), st)
        head_before = st['head']
        obj_rev_before = st['object_revision']
        call_json(*archive, 'protect', '--live', '--salvage', ok=False)
        check(not repo.exists(), 'protection started under exhaustion')
        check(owner_status(archive)['protection'] == 'failed', 'maintenance refusal not visible')

        # 1. Large-file resume must be rejected while preserving producer obligation and prefix.
        call_json(*push, '--once', *live, ok=False)
        st = owner_status(archive, expected_pid=proc.pid)
        check(st['head'] == head_before and st['object_revision'] == obj_rev_before, st)
        pstat = call_json(*producer, 'status')[0]
        check(pstat['pending_items'] == 0 and pstat['pending_objects'] == 1, pstat)
        check(pstat['rejected_items'] == 0, pstat)

        # 2. New fact delivery must also be rejected with no fake ack and no permanent rejection.
        m2_uid = observe('message', 'm2', room='r', sender='p', time=2, order=2, text='blocked-by-low-space')
        call_json(*push, '--once', *live, ok=False)
        st = owner_status(archive, expected_pid=proc.pid)
        check(st['head'] == head_before and st['object_revision'] == obj_rev_before, st)
        pstat = call_json(*producer, 'status')[0]
        check(pstat['pending_items'] == 1 and pstat['pending_objects'] == 1, pstat)
        check(pstat['rejected_items'] == 0, pstat)

        check(st['transient_errors'] >= 2 and st['space']['refusals'] >= 3, st)
        check(st['last_receipt_ms'] is None, 'reported nonexistent receipt')

    # Normal restart: both the unconfirmed fact and the 4 MiB prefix resume cleanly.
    with run_owner(binary, root, '--web-port', '0', stop_signal=signal.SIGTERM) as (proc, _ready, _logs):
        st = owner_status(archive, expected_pid=proc.pid)
        check(st['space']['state'] not in ('critical', 'exhausted'), st)
        check(st['head'] == head_before and st['object_revision'] == obj_rev_before, st)

        # If the previous low-space failure scheduled an object retry backoff, wait until due.
        pstat = call_json(*producer, 'status')[0]
        retry_at_ms = pstat.get('next_object_retry_at_ms')
        if retry_at_ms is not None:
            delay = (retry_at_ms / 1000.0) - time.time() + 0.35
            if delay > 0:
                check(delay <= 15.0, f'unexpectedly long retry backoff: {delay}s')
                time.sleep(delay)

        rounds = call_json(*push, *live)
        check(sum(r['facts'] for r in rounds) == 1, rounds)
        check(sum(r['rejected_facts'] for r in rounds) == 0, rounds)
        check(sum(r['verified'] for r in rounds) == 1, rounds)
        check(sum(r['failed_objects'] for r in rounds) == 0, rounds)
        check(sum(r['sent_bytes'] for r in rounds) == len(tail), rounds)
        resumed = [r['resumed_at'] for r in rounds if r['verified']]
        check(resumed == [chunk], f'existing 4 MiB prefix was not preserved: {rounds}')

        pstat = call_json(*producer, 'status')[0]
        check(
            pstat['pending_items'] == 0
            and pstat['rejected_items'] == 0
            and pstat['pending_objects'] == 0
            and pstat['failed_objects'] == 0,
            pstat,
        )
        st = owner_status(archive, expected_pid=proc.pid)
        check(st['head'] == head_before + 1 and st['object_revision'] > obj_rev_before, st)

        recovered = wait_for(
            lambda: (
                owner_status(archive, expected_pid=proc.pid)
                if owner_status(archive, expected_pid=proc.pid)['web']['state'] == 'ready'
                else None
            ),
            'web did not become ready after normal restart',
        )
        port = recovered['web']['port']
        wait_for(lambda: http_get_json(port, 'search?text=blocked-by-low-space')['total'] == 1,
                 'fact recovered after low space not searchable')
        check(http_get_bytes(port, f'media/{handle}/{digest}') == data,
              'resumed large original bytes corrupted')

    audit = call_json(*archive, 'audit')[0]
    check(audit['missing'] == [] and [o['hash'] for o in audit['objects']] == [digest], audit)
    check(call_json(*archive, 'fact', m2_uid)[0]['fact']['uid'] == m2_uid, 'm2 missing after restart')


def verify_projection_stall(binary, work):
    """A locked Catalog and idle delivery peer cannot hold up authoritative commits."""
    root = work / 'lock'
    archive = [binary, '--root', root]
    identity = call_json(*archive, 'init', '--account', 'test')[0]
    producer, observe, pins = make_producer_helpers(binary, work / 'lock-q', work / 'lock.jsonl')
    live = [*producer, 'push', *pins(identity), '--once', '--', *archive, 'receive-stream', '--live']
    with run_owner(binary, root, '--web-port', '0') as (proc, _, _logs):
        port = wait_for(lambda: owner_status(archive)['web']['port'], 'no web port')
        current = (root / 'catalog/current').read_text()
        lock = sqlite3.connect(root / 'catalog' / current / 'catalog.db')
        try:
            lock.execute('BEGIN IMMEDIATE')
            with socket.socket(socket.AF_UNIX) as idle:
                idle.settimeout(3)
                idle.connect(str(root / 'delivery.sock'))
                check(idle.recv(4096), 'no receiver identity')
                for n in (1, 2):
                    observe('message', f'm{n}', room='r', sender='p', time=n, order=n, text='lockedcatalog')
                    reply = call_json(*live, timeout=4)[0]
                    check(reply['facts'] == 1, reply)
                status = owner_status(archive, proc.pid)
                check(status['head'] == 2 and status['web']['consumed'] == 0, status)
                check('lockedcatalog' not in json.dumps(status), 'owner status exposed text')
        finally:
            lock.rollback()
            lock.close()
        def caught_up():
            view = owner_status(archive, proc.pid)['web']
            return view['state'] == 'ready' and view['consumed'] == 2 and view['search_ready']
        wait_for(caught_up, 'projection did not catch up after unlock')
        check(http_get_json(port, 'search?text=lockedcatalog')['total'] == 2,
              'ready projection did not include both receipts')
        check(owner_status(archive, proc.pid)['head'] == 2, 'owner changed during recovery')


def run(binary, work):
    verify_headless_owner(binary, work)
    verify_catalog_fault_and_recovery(binary, work)
    verify_http_port_conflict_and_recovery(binary, work)
    verify_low_space_guard_and_resume(binary, work)
    verify_projection_stall(binary, work)
    print(
        'PASS: headless owner, exclusive writer, socket permissions/cleanup, periodic scrub, '
        'catalog pointer fault/recovery, HTTP port conflict/recovery, low-space resume guard and locked Catalog isolation'
    )


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='wx-o-') as tmp:
        run(args.binary.resolve(strict=True), Path(tmp))
