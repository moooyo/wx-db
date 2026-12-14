"""Black-box synthetic delivery, resume, duplicate, live visibility and restore checks."""
import hashlib
import json
from pathlib import Path
import selectors
import signal
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parent))
from verify_release import check, server


def run(binary, work):
    queue = work / 'queue'
    root = work / 'vault'
    payload = work / 'source.bin'
    snapshot = work / 'rows.jsonl'
    chunk = 4 * 1024 * 1024
    data = bytes(range(256)) * (chunk // 256) + b'final bytes'
    payload.write_bytes(data)
    digest = hashlib.sha256(data).hexdigest()
    producer = [binary, '--root', queue, 'producer', '--account', 'test', '--producer', 'mac']
    archive = [binary, '--root', root]

    def call(*cmd, ok=True):
        result = subprocess.run(cmd, capture_output=True, timeout=25)
        if not ok:
            check(result.returncode != 0, 'expected failure')
            return
        check(result.returncode == 0, result.stderr.decode())
        return [json.loads(s) for s in result.stdout.splitlines()]

    def observe(stream, record, **fields):
        snapshot.write_text(json.dumps(dict(generation='one', stream=stream, record=record,
                                            payload=fields)) + '\n', encoding='utf8')
        call(*producer, 'observe', snapshot)
        return call(*producer, 'head', 'one', stream, record)[0]['last_observation_uid']

    def pins(identity):
        return ['--destination', identity['uid'], '--incarnation', identity['incarnation']]

    def wait_for(predicate, detail):
        until = time.monotonic() + 15
        while time.monotonic() < until:
            if predicate():
                return
            time.sleep(.1)
        raise RuntimeError(detail)

    ident = call(*archive, 'init', '--account', 'test')[0]
    push = [*producer, 'push', *pins(ident)]
    transport = ['--', *archive, 'receive-stream']
    message = observe('message', 'm', room='r', sender='p', time=1, order=1, text='meeting')
    call(*producer, 'push', '--destination', ident['uid'], '--incarnation', 'wrong', *transport, ok=False)
    check(call(*archive, 'status')[0]['head'] == 0, 'sent to unpinned receiver')
    call(*push, '--once', *transport)
    handle = call(*archive, 'fact', message)[0]['anchor']
    for slot in ('x', 'y'):
        uid = observe('attachment', slot, target=handle, slot=slot, room='r', role='original',
                      media_kind='file', hash=digest)
        check(call(*producer, 'status')[0]['unstaged_attachments'] == 1, 'unstaged original hidden')
        call(*producer, 'stage', uid, payload)
    check(call(*producer, 'status')[0]['unstaged_attachments'] == 0, 'staged original still outstanding')
    payload.unlink()
    first = call(*push, '--once', *transport)[0]
    check(first['sent_bytes'] == chunk and first['verified'] == 0, first)
    status = call(*producer, 'status')[0]
    check(status['pending_items'] == 0 and status['pending_objects'] == 2, status)
    check(call(*archive, 'coverage')[0]['unavailable_objects'] == 1, 'partial became visible')
    backup = work / 'partial'
    point = call(*archive, 'backup', backup)[0]
    check(not point['complete'] and point['missing'] == [digest], 'partial entered backup')
    call(*archive, 'verify-bundle', backup, ok=False)
    observe('message', 'new', room='r', sender='p', time=2, order=2, text='meeting')
    service = subprocess.Popen([*archive, 'serve', '--port', '0', '--delivery'],
                               stderr=subprocess.PIPE, text=True)
    follower = None
    try:
        with selectors.DefaultSelector() as sel:
            sel.register(service.stderr, selectors.EVENT_READ)
            check(sel.select(20), 'server startup timeout')
        line = service.stderr.readline().strip()
        check(line.startswith('Read-only local view: http://127.0.0.1:'), line)
        url = line.split()[-1]
        client = urllib.request.build_opener(urllib.request.ProxyHandler({}))

        def get(path):
            with client.open(url + path, timeout=5) as r:
                return json.load(r)

        live = [*transport, '--live']
        resume = call(*push, '--once', *live)[0]
        check(resume == dict(facts=1, rejected_facts=0, coverage=0, rejected_coverage=0,
                             verified=1, sent_bytes=11, resumed_at=chunk, failed_objects=0),
              resume)
        wait_for(lambda: get('status')['media_revision'] > 0, 'object-only notification missing')
        check(get('search?text=meeting')['total'] == 2, 'fact backlog stalled behind media')
        check(get('coverage')['unavailable_objects'] == 0, 'availability did not advance')
        with client.open(url + f'media/{handle}/{digest}', timeout=10) as response:
            check(response.read() == data, 'wrong original')
        duplicate = call(*push, *live)
        check(sum(r['verified'] for r in duplicate) == 1 and not sum(r['sent_bytes'] for r in duplicate),
              'duplicate content retransmitted')
        # Fail the first transport startup. Retrying must not require a new observation.
        marker = work / 'first-attempt'
        fail_once = ('import os,sys,pathlib; p=pathlib.Path(sys.argv[1]); '
                     'os.execv(sys.argv[2],sys.argv[2:]) if p.exists() else p.touch(); sys.exit(5)')
        observe('message', 'after', room='r', sender='p', time=3, order=3, text='meeting')
        follower = subprocess.Popen([*push, '--follow', '--', sys.executable, '-I', '-c', fail_once,
                                     marker, *live[1:]], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        wait_for(lambda: get('search?text=meeting')['total'] == 3, 'follow missed new fact')
        call(*push, '--once', *live, ok=False)
        # Wait for the idle path, then observe from an independent journal connection.
        time.sleep(2.2)
        observe('message', 'awake', room='r', sender='p', time=4, order=4, text='meeting')
        wait_for(lambda: get('search?text=meeting')['total'] == 4, 'idle poll missed a commit')
    finally:
        for p in (follower, service):
            if p is not None and p.poll() is None:
                p.send_signal(signal.SIGTERM)
                try:
                    p.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    p.kill()
                    p.wait()
                    raise
    check(not (root / 'delivery.sock').exists(), 'socket not removed')
    check(len(call(*archive, 'audit')[0]['objects']) == 1, 'expected one original')
    restored = [binary, '--root', work / 'restored']
    # The intentionally incomplete cut is restored, with a non-success status.
    call(*restored, 'restore', backup, ok=False)
    new_id = call(*restored, 'status')[0]['archive']
    check(new_id['uid'] == ident['uid'] and new_id['incarnation'] != ident['incarnation'], 'identity')
    replacement = ['--', *restored, 'receive-stream']
    call(*push, *replacement, ok=False)
    call(*producer, 'push', *pins(new_id), *replacement, ok=False)
    report = call(*producer, 'reoffer', *pins(new_id))[0]
    check(len(report['reoffered_uids']) == 6, report)
    rounds = call(*producer, 'push', *pins(new_id), *replacement)
    check(sum(r['sent_bytes'] for r in rounds) == len(data), rounds)
    check(call(*restored, 'audit') == call(*archive, 'audit'), 'restore repair did not converge')
    check(call(*producer, 'status')[0]['pending_objects'] == 0, 'unconfirmed originals')
    verify_media_isolation(binary, work)
    verify_conflict_and_remote_corruption(binary, work)
    print('PASS: pinned delivery, 4 MiB restart, shared bytes, live query, follow, sender lock, restore repair, media isolation, fact conflict quarantine and remote object corruption backoff')


def verify_media_isolation(binary, work):
    queue = work / 'iso-queue'
    root = work / 'iso-vault'
    snapshot = work / 'iso-rows.jsonl'
    producer = [binary, '--root', queue, 'producer', '--account', 'test', '--producer', 'mac']
    archive = [binary, '--root', root]

    def call(*cmd, ok=True):
        result = subprocess.run(cmd, capture_output=True, timeout=25)
        if not ok:
            check(result.returncode != 0, f'expected failure: {cmd}')
            return
        check(result.returncode == 0, result.stderr.decode())
        return [json.loads(s) for s in result.stdout.splitlines()]

    def observe(stream, record, **fields):
        snapshot.write_text(json.dumps(dict(generation='one', stream=stream, record=record,
                                            payload=fields)) + '\n', encoding='utf8')
        call(*producer, 'observe', snapshot)
        return call(*producer, 'head', 'one', stream, record)[0]['last_observation_uid']

    def pins(identity):
        return ['--destination', identity['uid'], '--incarnation', identity['incarnation']]

    def wait_for(predicate, detail, limit=15):
        until = time.monotonic() + limit
        while time.monotonic() < until:
            if predicate():
                return
            time.sleep(.1)
        raise RuntimeError(detail)

    ident = call(*archive, 'init', '--account', 'test')[0]
    push = [*producer, 'push', *pins(ident)]
    transport = ['--', *archive, 'receive-stream']

    bad_data = b'broken-staged-original'
    good_data = b'healthy-staged-original'
    bad_hash = hashlib.sha256(bad_data).hexdigest()
    good_hash = hashlib.sha256(good_data).hexdigest()
    bad_src = work / 'bad.bin'
    good_src = work / 'good.bin'
    bad_src.write_bytes(bad_data)
    good_src.write_bytes(good_data)

    msg = observe('message', 'm1', room='r', sender='p', time=1, order=1, text='isolation-check')
    call(*push, '--once', *transport)
    handle = call(*archive, 'fact', msg)[0]['anchor']

    bad_uid = observe('attachment', 'bad', target=handle, slot='bad', room='r', role='original',
                      media_kind='file', hash=bad_hash)
    call(*producer, 'stage', bad_uid, bad_src)
    good_uid = observe('attachment', 'good', target=handle, slot='good', room='r', role='original',
                       media_kind='file', hash=good_hash)
    call(*producer, 'stage', good_uid, good_src)

    # Remove the older staged file so non-follow drain must isolate it, deliver the good one,
    # and exit non-zero instead of falsely claiming success.
    bad_staged = queue / 'staged' / bad_hash
    bad_staged.unlink()
    call(*push, *transport, ok=False)

    status = call(*producer, 'status')[0]
    check(status['pending_items'] == 0, status)
    check(status['pending_objects'] == 1, status)
    check(status['failed_objects'] == 1, status)
    check(status['waiting_objects'] == 1, status)
    check(status['next_object_retry_at_ms'] is not None, status)
    audit = subprocess.run([*archive, 'audit'], capture_output=True, timeout=25)
    check(audit.returncode != 0, 'missing bad object should fail archive audit')
    audit_report = json.loads(audit.stdout.splitlines()[0])
    check(any(o['hash'] == good_hash for o in audit_report['objects']), audit_report)
    check(audit_report['missing'] == [bad_hash], audit_report)

    # A second immediate non-follow drain while bad is backed off must still fail.
    call(*push, *transport, ok=False)

    # Follow mode must deliver new messages, avoid busy-polling while bad stays missing,
    # and wake up automatically after repair without any new observation.
    spawn_log = work / 'spawns.log'
    count_wrapper = ('import os,pathlib,sys; '
                     'p=pathlib.Path(sys.argv[1]); '
                     'open(p,"a",encoding="utf8").write("x\\n"); '
                     'os.execv(sys.argv[2],sys.argv[2:])')
    follower = subprocess.Popen(
        [*push, '--follow', '--', sys.executable, '-I', '-c', count_wrapper,
         spawn_log, *transport[1:]],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        # Wait long enough for initial connect + 1st retry (2s) while still in 4s backoff.
        time.sleep(3.5)
        spawns_missing = len(spawn_log.read_text(encoding='utf8').splitlines())
        check(spawns_missing <= 3, f'excessive polling while staged media missing: {spawns_missing}')

        # New message delivers promptly despite missing media.
        observe('message', 'm2', room='r', sender='p', time=2, order=2, text='still-delivered')
        wait_for(lambda: call(*producer, 'status')[0]['pending_items'] == 0,
                 'follow stalled new message behind missing media')

        # Repair staged file without writing any new observation; follow wakes up when due.
        bad_staged.write_bytes(bad_data)
        wait_for(lambda: call(*producer, 'status')[0]['pending_objects'] == 0,
                 'follow did not wake up to deliver repaired media', limit=20)
        repaired = call(*producer, 'status')[0]
        check(repaired['failed_objects'] == 0 and repaired['waiting_objects'] == 0
              and repaired['next_object_retry_at_ms'] is None, repaired)
    finally:
        if follower.poll() is None:
            follower.send_signal(signal.SIGTERM)
            try:
                follower.wait(timeout=8)
            except subprocess.TimeoutExpired:
                follower.kill()
                follower.wait()
                raise
    check(call(*archive, 'status')[0]['head'] == 4, 'follow missed new message fact')
    check(call(*archive, 'audit')[0]['missing'] == [], 'archive still missing repaired object')

    # Switching to a new archive instance must not reuse old failure/backoff state.
    bad_staged.unlink()
    call(*push, *transport, ok=True)  # Already verified on ident, so nothing to send.
    bad2_data = b'switch-target-original'
    bad2_hash = hashlib.sha256(bad2_data).hexdigest()
    bad2_src = work / 'bad2.bin'
    bad2_src.write_bytes(bad2_data)
    bad2_uid = observe('attachment', 'bad2', target=handle, slot='bad2', room='r', role='original',
                       media_kind='file', hash=bad2_hash)
    call(*producer, 'stage', bad2_uid, bad2_src)
    (queue / 'staged' / bad2_hash).unlink()
    call(*push, *transport, ok=False)
    check(call(*producer, 'status')[0]['failed_objects'] == 1, 'expected failure before switch')

    alt_archive = [binary, '--root', work / 'iso-vault-2']
    alt_id = call(*alt_archive, 'init', '--account', 'test')[0]
    call(*producer, 'reoffer', *pins(alt_id))
    after_switch = call(*producer, 'status')[0]
    check(after_switch['failed_objects'] == 0 and after_switch['waiting_objects'] == 0, after_switch)
    (queue / 'staged' / bad_hash).write_bytes(bad_data)
    (queue / 'staged' / bad2_hash).write_bytes(bad2_data)
    call(*producer, 'push', *pins(alt_id), '--', *alt_archive, 'receive-stream')
    check(call(*producer, 'status')[0]['pending_objects'] == 0, 'switch target drain incomplete')
    check(call(*alt_archive, 'audit')[0]['missing'] == [], 'switch target missing objects')


def verify_conflict_and_remote_corruption(binary, work):
    queue = work / 'lr-queue'
    root = work / 'lr-vault'
    snapshot = work / 'lr-rows.jsonl'
    producer = [binary, '--root', queue, 'producer', '--account', 'test', '--producer', 'mac']
    archive = [binary, '--root', root]

    def call(*cmd, ok=True):
        result = subprocess.run(cmd, capture_output=True, timeout=25)
        if not ok:
            check(result.returncode != 0, f'expected failure: {cmd}')
            return
        check(result.returncode == 0, result.stderr.decode())
        return [json.loads(s) for s in result.stdout.splitlines()]

    def observe(stream, record, **fields):
        snapshot.write_text(json.dumps(dict(generation='one', stream=stream, record=record,
                                            payload=fields)) + '\n', encoding='utf8')
        call(*producer, 'observe', snapshot)
        return call(*producer, 'head', 'one', stream, record)[0]['last_observation_uid']

    def pins(identity):
        return ['--destination', identity['uid'], '--incarnation', identity['incarnation']]

    def wait_for(predicate, detail, limit=15):
        until = time.monotonic() + limit
        while time.monotonic() < until:
            if predicate():
                return
            time.sleep(.1)
        raise RuntimeError(detail)

    ident = call(*archive, 'init', '--account', 'test')[0]
    push = [*producer, 'push', *pins(ident)]
    transport = ['--', *archive, 'receive-stream']

    # Pre-seed a conflicting coordinate at (mac, one, message, conflict, v1).
    pre_file = work / 'pre.jsonl'
    pre_fact = dict(uid='obs_preexisting_conflict', account='test', producer='mac',
                    generation='one', stream='message', record='conflict', version=1,
                    observed=1, payload=dict(room='r', sender='p', time=1, order=1,
                                             text='preexisting'))
    pre_file.write_text(json.dumps(pre_fact) + '\n', encoding='utf8')
    call(*archive, 'import', pre_file)

    # Observe conflicting v1, same-key successor v2, and unrelated healthy message.
    observe('message', 'conflict', room='r', sender='p', time=2, order=2, text='bad-v1')
    observe('message', 'conflict', room='r', sender='p', time=3, order=3, text='blocked-v2')
    good1 = observe('message', 'good1', room='r', sender='p', time=4, order=4, text='good-one')

    # Non-follow drain must quarantine conflict v1, block successor v2, deliver good1, and exit non-zero.
    call(*push, *transport, ok=False)
    check(call(*archive, 'status')[0]['head'] == 2, 'expected preexisting + good1 only')
    check(call(*archive, 'fact', good1)[0]['fact']['uid'] == good1, 'good1 missing')
    status = call(*producer, 'status')[0]
    check(status['rejected_items'] == 1 and status['pending_items'] == 1, status)

    # Second immediate non-follow drain must still fail while unresolved rejection remains.
    call(*push, *transport, ok=False)

    # Follow mode must not busy-poll when only rejected/blocked records remain, must stay quiet
    # on another same-key successor, and must promptly deliver a new unrelated record.
    spawn_log = work / 'lr-spawns.log'
    count_wrapper = ('import os,pathlib,sys; '
                     'p=pathlib.Path(sys.argv[1]); '
                     'open(p,"a",encoding="utf8").write("x\\n"); '
                     'os.execv(sys.argv[2],sys.argv[2:])')
    follower = subprocess.Popen(
        [*push, '--follow', '--', sys.executable, '-I', '-c', count_wrapper,
         spawn_log, *transport[1:]],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        time.sleep(3.5)
        spawns_idle = len(spawn_log.read_text(encoding='utf8').splitlines())
        check(spawns_idle <= 2, f'follow busy-polled on quarantined conflict: {spawns_idle}')

        observe('message', 'conflict', room='r', sender='p', time=5, order=5, text='blocked-v3')
        time.sleep(2.5)
        spawns_blocked = len(spawn_log.read_text(encoding='utf8').splitlines())
        check(spawns_blocked == spawns_idle,
              f'follow spawned transport for blocked same-key successor: {spawns_idle} -> {spawns_blocked}')

        good2 = observe('message', 'good2', room='r', sender='p', time=6, order=6, text='good-two')
        # Poll the producer, not a second exclusive archive owner competing with receive-stream.
        # The two blocked successors must remain pending after good2 is acknowledged.
        wait_for(lambda: call(*producer, 'status')[0]['pending_items'] == 2,
                 'follow stalled unrelated message behind quarantined conflict')
    finally:
        if follower.poll() is None:
            follower.send_signal(signal.SIGTERM)
            try:
                follower.wait(timeout=8)
            except subprocess.TimeoutExpired:
                follower.kill()
                follower.wait()
                raise

    check(call(*archive, 'status')[0]['head'] == 3, 'expected preexisting + good1 + good2 only')
    check(call(*archive, 'fact', good2)[0]['fact']['uid'] == good2, 'good2 missing')

    # LR04: remote pre-existing corrupted object backs off independently without being overwritten
    # while healthy media continues, and recovers once repaired remotely.
    m_queue = work / 'lr04-queue'
    m_root = work / 'lr04-vault'
    m_producer = [binary, '--root', m_queue, 'producer', '--account', 'test', '--producer', 'mac']
    m_archive = [binary, '--root', m_root]
    m_id = call(*m_archive, 'init', '--account', 'test')[0]
    m_push = [*m_producer, 'push', *pins(m_id)]
    m_transport = ['--', *m_archive, 'receive-stream']

    def m_observe(stream, record, **fields):
        snapshot.write_text(json.dumps(dict(generation='one', stream=stream, record=record,
                                            payload=fields)) + '\n', encoding='utf8')
        call(*m_producer, 'observe', snapshot)
        return call(*m_producer, 'head', 'one', stream, record)[0]['last_observation_uid']

    msg_uid = m_observe('message', 'm1', room='r', sender='p', time=1, order=1, text='lr04')
    call(*m_push, '--once', *m_transport)
    handle = call(*m_archive, 'fact', msg_uid)[0]['anchor']

    bad_data = b'remote-preexisting-corrupt-original'
    good_data = b'remote-healthy-original'
    bad_hash = hashlib.sha256(bad_data).hexdigest()
    good_hash = hashlib.sha256(good_data).hexdigest()
    bad_src = work / 'lr04-bad.bin'
    good_src = work / 'lr04-good.bin'
    bad_src.write_bytes(bad_data)
    good_src.write_bytes(good_data)

    # Pre-seed bad_data in archive, then corrupt the stored remote object file on disk.
    call(*m_archive, 'put', bad_src)
    remote_bad_path = m_root / 'objects' / bad_hash[:2] / bad_hash
    corrupt_bytes = bytes([bad_data[0] ^ 0xff]) + bad_data[1:]
    remote_bad_path.write_bytes(corrupt_bytes)

    bad_uid = m_observe('attachment', 'bad', target=handle, slot='bad', room='r', role='original',
                        media_kind='file', hash=bad_hash)
    call(*m_producer, 'stage', bad_uid, bad_src)
    good_uid = m_observe('attachment', 'good', target=handle, slot='good', room='r', role='original',
                         media_kind='file', hash=good_hash)
    call(*m_producer, 'stage', good_uid, good_src)

    # Non-follow drain must isolate bad remote object, deliver good object, leave corrupt bytes untouched, and fail.
    call(*m_push, *m_transport, ok=False)
    check(remote_bad_path.read_bytes() == corrupt_bytes, 'remote corrupted original was overwritten')
    good_remote_path = m_root / 'objects' / good_hash[:2] / good_hash
    check(good_remote_path.read_bytes() == good_data, 'good object was not delivered')
    m_status = call(*m_producer, 'status')[0]
    check(m_status['pending_objects'] == 1 and m_status['failed_objects'] == 1
          and m_status['waiting_objects'] == 1, m_status)
    failures = call(*m_producer, 'failures')[0]
    check(len(failures) == 1 and 'remote existing object corrupt' in failures[0]['last_error'],
          failures)

    # Damage survives a process restart. Neither direct reads nor a new Range request
    # may return those bytes; a different healthy binding must remain readable.
    check(call(*m_archive, 'status')[0]['quarantined_objects'] == 1, 'no persisted quarantine')
    call(*m_archive, 'object', bad_hash, ok=False)
    check(call(*m_archive, 'coverage')[0]['unavailable_objects'] == 1, 'quarantine not counted')
    inbox = work / 'quarantine-inbox'
    inbox.mkdir()
    with server(binary, m_root, inbox) as base:
        client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        for digest, expected in [(bad_hash, 404), (good_hash, 206)]:
            req = urllib.request.Request(base + f'media/{handle}/{digest}', headers={'Range': 'bytes=0-3'})
            try:
                with client.open(req, timeout=5) as r:
                    check(r.status == expected and r.read() == good_data[:4], 'wrong range response')
            except urllib.error.HTTPError as error:
                check(error.code == expected == 404, 'unexpected media failure')

    # Repair remote original on disk; follow wakes on backoff schedule and verifies cleanly.
    remote_bad_path.write_bytes(bad_data)
    follower2 = subprocess.Popen([*m_push, '--follow', *m_transport],
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        wait_for(lambda: call(*m_producer, 'status')[0]['pending_objects'] == 0,
                 'follow did not verify repaired remote original', limit=20)
        repaired = call(*m_producer, 'status')[0]
        check(repaired['failed_objects'] == 0 and repaired['waiting_objects'] == 0, repaired)
    finally:
        if follower2.poll() is None:
            follower2.send_signal(signal.SIGTERM)
            try:
                follower2.wait(timeout=8)
            except subprocess.TimeoutExpired:
                follower2.kill()
                follower2.wait()
                raise
    check(call(*m_archive, 'status')[0]['quarantined_objects'] == 0, 'reverification did not lift quarantine')
    check(call(*m_archive, 'audit')[0]['missing'] == [], 'archive audit failed after remote repair')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='wx-d-') as temp:
        run(Path(sys.argv[1]).resolve(strict=True), Path(temp))
