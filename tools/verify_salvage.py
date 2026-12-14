"""Exercise encrypted exception cuts with a real owner, age and the independent reader."""
import argparse
import hashlib
import json
from pathlib import Path
import selectors
import signal
import subprocess
import sys
import tempfile


def check(condition, detail):
    if not condition:
        raise RuntimeError(detail)


def run(*args, fail=False, data=None):
    result = subprocess.run(args, input=data, capture_output=True, timeout=45)
    check((result.returncode != 0) == fail, (args, result.stderr.decode(errors='replace')))
    if fail:
        check(not result.stdout, 'unexpected partial output')
    return result.stdout


def verify(binary, work):
    source, repo, key = (work / name for name in ('source', 'repo', 'key'))
    run('age-keygen', '-o', key)
    auth = ['--identity', key]
    archive = [binary, '--root', source]
    run(*archive, 'init', '--account', 'demo')
    fixture = work / 'sample'
    fixture.write_bytes(b'original')
    damaged = json.loads(run(*archive, 'put', fixture))['hash']
    old = json.loads(run(*archive, 'protect', repo, *auth))
    check(old['complete'] and old['profile'] == 'strict', old)
    run(*archive, 'protect', repo, *auth, '--salvage', fail=True)
    drill = json.loads(run(*archive, 'drill-point', repo, old['point'], *auth,
                           '--domain', 'trial', '--valid-seconds', '300', '--record'))
    drill_id = drill['drill_id']
    member = json.loads(run(*archive, 'verify-member', repo, old['point'], damaged, *auth, '--drill-id', drill_id))
    check(member['evidence']['state'] == 'current' and not member['evidence']['independent_domain_verified']
          and not member['evidence']['authorizes_reclamation'], member)
    fixture.write_text('<div id="js_content"><p>readable</p>'
                       '<img data-src="https://example.invalid/unbound"></div>', encoding='utf-8')
    cap = json.loads(run(*archive, 'import-html', fixture, '--publisher', 'pub', '--publication', 'post',
                         '--capture', 'one', '--observed-ms', '10', '--editorial-order', '1', '--attested-full'))
    late = b'late object'
    digest = hashlib.sha256(late).hexdigest()
    items = [dict(node='root', slot=s, role='file', representation='source', hash=digest) for s in ('a', 'b')]
    msg = dict(account='demo', producer='fixture', generation='one', record='chat', uid='chat',
               version=1, observed=11, stream='message',
               payload=dict(room='room', sender='sender', time=11, order=1, text='aftergap',
                            resources=dict(version=1, complete=True, items=items)))
    run(*archive, 'import', '-', data=(json.dumps(msg) + '\n').encode())
    original = source / 'objects' / damaged[:2] / damaged
    original.write_bytes(b'damaged!')
    scrub = subprocess.run([*archive, 'scrub'], capture_output=True, timeout=30)
    check(scrub.returncode != 0 and json.loads(scrub.stdout)['damaged'] == [damaged], 'quarantine')
    stale = work / 'source-request'
    stale.write_bytes(run(*archive, 'repair-request', damaged))
    facts = run(*archive, 'export')
    run(*archive, 'protect', repo, *auth, fail=True)
    owner = subprocess.Popen([*archive, 'serve', '--port', '0', '--protection-repo', repo,
                              '--protection-identity', key], stderr=subprocess.PIPE)
    try:
        with selectors.DefaultSelector() as sel:
            sel.register(owner.stderr, selectors.EVENT_READ)
            check(sel.select(20), 'owner startup timed out')
        check(owner.stderr.readline().startswith(b'Read-only local view:'), 'owner not ready')
        run(*archive, 'protect', '--live', fail=True)
        saved = json.loads(run(*archive, 'protect', '--live', '--salvage'))
        run(*archive, 'protect', '--live', fail=True)
    finally:
        if owner.poll() is None:
            owner.send_signal(signal.SIGINT)
            try:
                owner.wait(timeout=20)
            except subprocess.TimeoutExpired:
                owner.kill()
                owner.wait()
                raise
        owner.stderr.close()
    gaps = dict(resource_gaps=1, missing_objects=1, omitted_publications=1)
    check(saved['profile'] == 'salvage' and not saved['complete'] and not saved['authorizes_reclamation']
          and saved['gaps'] == gaps and saved['cut'] == 3 and saved['object_revision'] == 3
          and saved['verified_objects'] == 2 and saved['new_objects'] == 2, saved)
    check(len(list((repo / 'roots').iterdir())) == 2, 'strict failure published a root')
    rejected_drill = [*archive, 'drill-point', repo, saved['point'], *auth,
                      '--domain', 'trial', '--valid-seconds', '300', '--record']
    run(*rejected_drill, fail=True)
    check(run(*archive, 'export') == facts, 'failed drill wrote evidence')
    withdrawn = json.loads(run(*archive, 'revoke-drill', drill_id, '--reason', 'retired trial'))
    check(withdrawn['state'] == 'revoked', withdrawn)
    run(*archive, 'verify-member', repo, old['point'], damaged, *auth, '--drill-id', drill_id, fail=True)
    source.rename(work / 'offline')
    point = saved['point']
    run(binary, 'diff-points', repo, old['point'], point, *auth, fail=True)
    delta = json.loads(run(binary, 'diff-points', repo, old['point'], point, *auth, '--after-salvage'))
    check(delta['after_gaps'] == gaps and delta['facts_added'] == 3 and delta['objects_added'] == 2
          and delta['objects_removed'] == 0 and delta['recoverable_removed'] == 1
          and delta['recoverable_added'] == 2, delta)
    read = [sys.executable, '-I', '-B', Path(__file__).with_name('read_repository.py')]
    args = [repo, point, *auth]
    ledger = work / 'gaps.jsonl'
    run(binary, 'verify-point', *args, fail=True)
    run(binary, 'verify-member', repo, point, cap['raw_hash'], *auth, fail=True)
    run(*read, *args, '--work-dir', work, fail=True)
    check(run(*read, *args, '--work-dir', work, '--salvage') == facts, 'independent export mismatch')
    report = json.loads(run(binary, 'verify-point', *args, '--salvage', '--gap-report', ledger))
    check(report['gaps'] == gaps and not report['complete'], report)
    entries = [json.loads(line) for line in ledger.read_text().splitlines()]
    check(len(entries) == 3 and entries[0]['owner'] == cap['uid'] and entries[0]['slot'] == 'img:0'
          and entries[1]['hash'] == damaged and entries[1]['reason'] == 'damaged'
          and entries[2]['hash'] == digest, entries)
    dest = work / 'restored'
    restored = [binary, '--root', dest]
    run(*restored, 'restore-point', *args, fail=True)
    check(not dest.exists(), 'implicit salvage activation')
    result = json.loads(run(*restored, 'restore-point', *args, '--salvage'))
    check(not result['verified']['complete'] and run(*restored, 'export') == facts, result)
    check(json.loads(run(*restored, 'drill-status', drill_id))['state'] == 'historical', 'inherited drill')
    check(json.loads(run(*restored, 'search', 'aftergap'))['total'] == 1, 'new chat unavailable')
    check(json.loads(run(*restored, 'article-search', 'readable'))['total'] == 1, 'article lost')
    run(*restored, 'repair-from-point', stale, repo, old['point'], *auth, fail=True)
    current = work / 'request'
    current.write_bytes(run(*restored, 'repair-request', damaged))
    run(*restored, 'repair-from-point', current, repo, old['point'], *auth)
    fixture.write_bytes(late)
    run(*restored, 'put', fixture)
    run(*restored, 'protect', repo, *auth, fail=True)
    partial = json.loads(run(*restored, 'protect', repo, *auth, '--salvage'))
    check(partial['gaps'] == dict(gaps, missing_objects=0, omitted_publications=0), partial)
    check(run(*restored, 'object', damaged) == b'original', 'wrong repair bytes')
    delta = json.loads(run(binary, 'diff-points', repo, point, partial['point'], *auth,
                           '--before-salvage', '--after-salvage'))
    check(delta['objects_added'] == 1 and delta['recoverable_added'] == 2
          and delta['recoverable_removed'] == delta['facts_added'] == 0, delta)
    # Validate classification and accounting independently of the encrypted root pin.
    root = json.loads(run('age', '-d', '-i', key, repo / 'roots' / (point + '.age')))
    recipient = run('age-keygen', '-y', key).decode().strip()
    for i in range(4):
        changed = dict(root, gaps=dict(root['gaps']))
        flags = ['--salvage']
        if i == 3:
            changed['format'] = 'wx-protected-2'
            del changed['gaps']
            flags = []
        else:
            changed['gaps'][list(gaps)[i]] += 1
        cipher = run('age', '-r', recipient, data=json.dumps(changed).encode())
        pin = hashlib.sha256(cipher).hexdigest()
        with (repo / 'roots' / (pin + '.age')).open('xb') as out:
            out.write(cipher)
        run(binary, 'verify-point', repo, pin, *auth, *flags, fail=True)
        run(*read, repo, pin, *auth, '--work-dir', work, *flags, fail=True)
    # Substituting a re-encrypted segment with a valid new pin must not let
    # the caller choose extra omissions or change the recorded reason.
    def path_for(ref):
        index = ref['id']
        return repo / 'data' / index[:2] / index[2:4] / (index + '.age')

    def replace_ref(data):
        encrypted = run('age', '-r', recipient, data=data)
        ref = dict(id=hashlib.sha256(encrypted).hexdigest(), hash=hashlib.sha256(data).hexdigest(),
                   bytes=len(data), cipher=dict(hash=hashlib.sha256(encrypted).hexdigest(), bytes=len(encrypted)))
        dest = path_for(ref)
        dest.parent.mkdir(parents=True, exist_ok=True)
        with dest.open('xb') as out:
            out.write(encrypted)
        return ref

    segment = json.loads(run('age', '-d', '-i', key, path_for(root['index'])))
    entries = [json.loads(v) for v in run('age', '-d', '-i', key, path_for(segment)).splitlines()]
    check(entries[0]['omitted'] == 'damaged', entries[0])
    for variant in ('reason', 'healthy'):
        forged = [dict(row) for row in entries]
        if variant == 'reason':
            forged[0]['omitted'] = 'missing'
        else:
            del forged[1]['codec'], forged[1]['stored']
            forged[1]['omitted'] = 'missing'
        ref = replace_ref(b''.join(json.dumps(x).encode() + b'\n' for x in forged))
        new_root = dict(root, index=replace_ref(json.dumps(ref).encode() + b'\n'))
        cipher = run('age', '-r', recipient, data=json.dumps(new_root).encode())
        pin = hashlib.sha256(cipher).hexdigest()
        with (repo / 'roots' / (pin + '.age')).open('xb') as out:
            out.write(cipher)
        run(binary, 'verify-point', repo, pin, *auth, '--salvage', fail=True)
        run(*read, repo, pin, *auth, '--work-dir', work, '--salvage', fail=True)

    # A later storage fault is not an authorized omission. No new ledger,
    # partial JSONL or restore target may be published on failure.
    path = path_for(entries[-1]['stored'])
    with path.open('r+b') as out:
        out.truncate(path.stat().st_size - 1)
    unpublished = work / 'failed-report'
    run(binary, 'verify-point', *args, '--salvage', '--gap-report', unpublished, fail=True)
    check(not unpublished.exists(), 'partial gap report published')
    run(*read, *args, '--work-dir', work, '--salvage', fail=True)
    rejected = work / 'rejected'
    run(binary, '--root', rejected, 'restore-point', *args, '--salvage', fail=True)
    check(not rejected.exists(), 'bad point activated')
    run(binary, 'verify-point', repo, old['point'], *auth)
    print('PASS: encrypted live salvage, independent reader, strict isolation, drill evidence, new chat, fresh tickets, gap counts and damage')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        verify(args.binary.resolve(), Path(work))
