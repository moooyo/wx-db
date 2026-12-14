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
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parent))
from verify_release import check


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
    check(call(*archive, 'backup', backup)[0]['missing'] == [digest], 'partial entered backup')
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
        check(resume == dict(facts=1, verified=1, sent_bytes=11, resumed_at=chunk), resume)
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
    print('PASS: pinned delivery, 4 MiB restart, shared bytes, live query, follow, sender lock and restore repair')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='wx-d-') as temp:
        run(Path(sys.argv[1]).resolve(strict=True), Path(temp))
