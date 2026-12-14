"""Local-only encrypted repository smoke test. Requires age, age-keygen and zstd."""
import argparse
import json
from pathlib import Path
import selectors
import signal
import subprocess
import sys
import tempfile
import time
import urllib.request

BASE = Path(__file__).resolve().parent.parent


def check(ok, message):
    if not ok:
        raise RuntimeError(message)


def run(*args, fail=False):
    result = subprocess.run(args, capture_output=True, timeout=90)
    check((result.returncode != 0) == fail, result.stderr.decode(errors='replace'))
    if fail:
        check(not result.stdout, 'unexpected output on failure')
    return result.stdout


def verify(binary, work):
    source, repo, identity, inbox = (work / name for name in ('src', 'repo', 'identity', 'inbox'))
    run('age-keygen', '-o', identity)
    inbox.mkdir()
    archive = [binary, '--root', source]
    key = ['--identity', identity]
    run(*archive, 'init', '--account', 'sample')
    run(*archive, 'import', BASE / 'tests/fixtures/demo.jsonl')
    html = work / 'page'
    html.write_text('<div id="js_content"><p>' + 'offline page ' * 2048 + '</p></div>', encoding='utf-8')
    cap = json.loads(run(*archive, 'import-html', html, '--publisher', 'pub', '--publication', 'one',
                         '--capture', 'capture1', '--observed-ms', '1', '--attested-full', '--editorial-order', '1'))
    reading = json.loads(run(*archive, 'read-capture', cap['uid']))
    expected = run(*archive, 'export')
    first = json.loads(run(*archive, 'protect', repo, *key))
    check(first['new_objects'] == 2 and first['compressed_objects'] == 2, first)
    repeated = json.loads(run(*archive, 'protect', repo, *key))
    check(repeated['new_objects'] == 0 and repeated['new_logical_bytes'] == 0, repeated)

    # A real owner serves queries and accepts a new immutable message while a
    # different thread encrypts and verifies a frozen database and large file.
    blob = work / 'original'
    with blob.open('wb') as out:
        for _ in range(64):
            out.write(b'\x42' * 1048576)
    large = json.loads(run(*archive, 'put', blob))['hash']
    run(*archive, 'protect', '--live', fail=True)
    run(*archive, 'serve', '--port', '0', '--room', 'r', '--protection-repo', repo,
        '--protection-identity', identity, fail=True)
    proc = subprocess.Popen([*archive, 'serve', '--port', '0', '--inbox', inbox,
                             '--protection-repo', repo, '--protection-identity', identity],
                            stderr=subprocess.PIPE, text=True)
    job = None
    try:
        with selectors.DefaultSelector() as sel:
            sel.register(proc.stderr, selectors.EVENT_READ)
            check(sel.select(30), 'owner did not start')
        line = proc.stderr.readline().strip()
        check(line.startswith('Read-only local view: http://127.0.0.1:'), line)
        base = line.split(' ')[-1]
        client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        def get(path):
            with client.open(base + path, timeout=10) as response:
                return json.load(response)
        check(get('search?text=afterfreeze')['total'] == 0, 'unexpected initial result')
        check((source / 'protect.sock').stat().st_mode & 0o777 == 0o600, 'socket permissions')
        known = set(repo.glob('data/*/*/*.age'))
        job = subprocess.Popen([*archive, 'protect', '--live'], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline and job.poll() is None:
            if set(repo.glob('data/*/*/*.age')) - known:
                break
            time.sleep(.005)
        check(job.poll() is None and time.monotonic() < deadline, 'did not observe live encryption')
        row = dict(account='sample', producer='smoke', generation='one', stream='message',
                   uid='late-uid', record='m', version=1, observed=123,
                   payload=dict(room='r', sender='p', time=123, order=123, text='afterfreeze'))
        incoming = inbox / 'late.part'
        incoming.write_text(json.dumps(row) + '\n', encoding='utf-8')
        incoming.rename(inbox / 'late.jsonl')
        check(get('status')['catalog']['messages'] >= 2, 'foreground query failed')
        stdout, stderr = job.communicate(timeout=90)
        check(job.returncode == 0, stderr.decode())
        online = json.loads(stdout)
        check(online['cut'] == first['cut'] and online['new_objects'] == 1
              and online['new_logical_bytes'] == blob.stat().st_size, online)
        deadline = time.monotonic() + 30
        while get('search?text=afterfreeze')['total'] != 1:
            check(time.monotonic() < deadline, 'inbox stalled')
            time.sleep(.1)
        after = json.loads(run(*archive, 'protect', '--live'))
        check(after['cut'] == online['cut'] + 1 and after['new_objects'] == 0, after)
    finally:
        if job is not None and job.poll() is None:
            job.kill()
            job.wait()
        if proc.poll() is None:
            proc.send_signal(signal.SIGINT)
            try:
                proc.wait(timeout=30)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
                raise
    check(not (source / 'protect.sock').exists(), 'stale protection socket')
    final = run(*archive, 'export')
    source.rename(work / 'offline')
    delta = json.loads(run(binary, 'diff-points', repo, online['point'], after['point'], *key))
    check(delta['facts_added'] == 1 and delta['objects_added'] == delta['objects_removed'] == 0, delta)
    for i, (point, raw) in enumerate([(first, expected), (online, expected), (after, final)]):
        reader = [sys.executable, '-I', '-B', BASE / 'tools/read_repository.py', repo, point['point'],
                  *key, '--work-dir', work]
        check(run(*reader) == raw, 'independent reader changed facts')
        recovered = [binary, '--root', work / f'copy{i}']
        restore = json.loads(run(*recovered, 'restore-point', repo, point['point'], *key))
        check(restore['restored']['incarnation'] != point['source_incarnation'], 'incarnation reused')
        check(json.loads(run(*recovered, 'read-capture', cap['uid'])) == reading, 'article changed')
        check(json.loads(run(*recovered, 'search', 'afterfreeze'))['total'] == int(i == 2), 'cut mismatch')
    drill = json.loads(run(binary, 'drill-point', repo, after['point'], *key,
                           '--domain', 'local-trial', '--valid-seconds', '60'))
    check(drill['point']['point'] == after['point'] and drill['validated_captures'] == 1
          and drill['indexed_articles'] == 1 and drill['excluded_articles'] == 0
          and drill['search_documents'] == 3 and drill['skipped_documents'] == 0
          and drill['expires_ms'] - drill['completed_ms'] == 60000
          and not drill['authorizes_reclamation'], drill)
    # A valid age envelope and a correct root pin still cannot override the
    # coordinates in the frozen database or the strict schema contract.
    import hashlib
    root_bytes = run('age', '-d', '-i', identity, repo / 'roots' / (after['point'] + '.age'))
    changed = json.loads(root_bytes)
    changed['cut'] += 1
    recipient = run('age-keygen', '-y', identity).decode().strip()
    ciphertext = subprocess.run(['age', '-r', recipient], input=json.dumps(changed).encode(),
                                capture_output=True, check=True, timeout=15).stdout
    bad_point = hashlib.sha256(ciphertext).hexdigest()
    with (repo / 'roots' / (bad_point + '.age')).open('xb') as out:
        out.write(ciphertext)
    run(binary, 'verify-point', repo, bad_point, *key, fail=True)
    run(sys.executable, '-I', '-B', BASE / 'tools/read_repository.py', repo, bad_point,
        *key, '--work-dir', work, fail=True)

    # Damage a shared, large encrypted member in this isolated synthetic repository.
    member = max(repo.glob('data/*/*/*.age'), key=lambda p: p.stat().st_size)
    check(member.stat().st_size > blob.stat().st_size, 'media was not stored raw')
    with member.open('r+b') as out:
        out.truncate(member.stat().st_size - 1)
    run(*reader, fail=True)
    run(binary, 'verify-point', repo, after['point'], *key, fail=True)
    run(binary, 'verify-point', repo, first['point'], *key)
    # A broken sibling must neither bless the point nor prevent recovery of a
    # separately authenticated compressed document from this restored host.
    run(binary, 'verify-member', repo, after['point'], large, *key, fail=True)
    digest = cap['document_hash']
    proof = json.loads(run(binary, 'verify-member', repo, after['point'], digest, *key))
    check(proof['object']['hash'] == digest and proof['codec'] == 'zstd'
          and not proof['authorizes_reclamation'], proof)
    run(binary, 'verify-member', repo, bad_point, digest, *key, fail=True)
    file = Path(recovered[2]) / 'objects' / digest[:2] / digest
    original = file.read_bytes()
    file.write_bytes(bytes(len(original)))
    result = subprocess.run([*recovered, 'scrub'], capture_output=True, timeout=30)
    check(result.returncode != 0 and json.loads(result.stdout)['damaged'] == [digest], 'damage not recorded')
    ticket = work / 'ticket'
    ticket.write_bytes(run(*recovered, 'repair-request', digest))
    run(*recovered, 'repair-from-point', ticket, repo, bad_point, *key, fail=True)
    check(file.read_bytes() == bytes(len(original)), 'bad point changed damaged evidence')
    repair = json.loads(run(*recovered, 'repair-from-point', ticket, repo, after['point'], *key))
    check(repair['source']['point'] == after['point'] and repair['source']['object']['hash'] == digest
          and repair['destination_incarnation'] != after['source_incarnation']
          and repair['installed_generation'] == repair['replaced_generation'] + 1, repair)
    run(*recovered, 'repair-from-point', ticket, repo, after['point'], *key, fail=True)
    check(file.read_bytes() == original and run(*recovered, 'export') == final, 'repair altered evidence')
    check(json.loads(run(*recovered, 'read-capture', cap['uid'])) == reading, 'reader after repair')
    run(binary, 'verify-point', repo, after['point'], *key, fail=True)
    print('PASS: age + zstd, incremental points, live cuts, independent reader, restores, shared damage and isolated member repair')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='wx-p-') as tmp:
        verify(args.binary.resolve(strict=True), Path(tmp))
