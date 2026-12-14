"""Synthetic owner-local checks for streaming, publication, recovery, and inbox updates."""
from contextlib import contextmanager
import json
from pathlib import Path
import selectors
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import wave


def check(ok, detail):
    if not ok:
        raise RuntimeError(detail)


def verify(binary, base):
    root = base / 'active'
    inbox = base / 'inbox'
    inbox.mkdir()

    def archive(*args, data=None):
        return json.loads(subprocess.run([binary, '--root', root, *args], check=True,
                          input=data, stdout=subprocess.PIPE, timeout=45).stdout)

    def fact(uid, stream, **payload):
        return (json.dumps(dict(uid=uid, producer='test', generation='one', account='demo',
                                record=uid, stream=stream, version=1, observed=1,
                                payload=payload)) + '\n').encode('utf-8')

    def message(uid, i):
        return fact(uid, 'message', room='r', sender='p', time=i, order=i, text='meeting')

    archive('init', '--account', 'demo')
    voice = base / 'sound.wav'
    with wave.open(str(voice), 'wb') as audio:
        audio.setparams((1, 2, 8000, 0, 'NONE', 'not compressed'))
        audio.writeframes(bytes(16000))
    digest = archive('put', voice)['hash']
    archive('import', '-', data=message('first', 1) + message('next', 2))
    anchor = archive('fact', 'first')['anchor']
    other = archive('fact', 'next')['anchor']
    archive('import', '-', data=fact('slot', 'attachment', target=anchor, room='r',
            slot='voice-1', role='original', media_kind='voice', hash=digest)
            + fact('model', 'derivation', model='fixture', hash=digest, kind='voice',
                   text='meeting audio', segments=[dict(start_ms=20, end_ms=100, text='meeting')]))
    check(archive('coverage')['current_placements'] == 1, 'missing placement')
    raw = b''
    for i, (target, text) in enumerate(((anchor, 'office'), (anchor, 'invoice'),
                                         (other, 'invoice, office'), (other, 'office'))):
        h = str(i + 1) * 64
        raw += fact('photo' + str(i), 'attachment', room='r', target=target, slot=str(i),
                    role='original', media_kind='image', hash=h)
        raw += fact('ocr' + str(i), 'derivation', model='fixture', hash=h, kind='ocr', text=text)
    archive('import', '-', data=raw)
    correlated = archive('search', 'office invoice', '--same-image')
    check(correlated['total'] == 1 and correlated['hits'][0]['root']['handle'] == other,
          'different images counted as a single match')
    check([e['object_hash'] for e in correlated['hits'][0]['evidence']] == ['3' * 64], 'wrong image')
    process = subprocess.Popen([binary, '--root', root, 'serve', '--port', '0', '--inbox', inbox],
                               stderr=subprocess.PIPE, text=True)
    try:
        import selectors
        with selectors.DefaultSelector() as sel:
            sel.register(process.stderr, selectors.EVENT_READ)
            check(sel.select(20), 'server startup timeout')
        line = process.stderr.readline().strip()
        check(line.startswith('Read-only local view: http://127.0.0.1:'), line)
        url = line.split()[-1]
        client = urllib.request.build_opener(urllib.request.ProxyHandler({}))

        def get(path):
            with client.open(url + path, timeout=10) as response:
                return json.load(response)

        def expect_error(path, code, headers=None):
            try:
                client.open(urllib.request.Request(url + path, headers=headers or {}), timeout=5).close()
            except urllib.error.HTTPError as exc:
                check(exc.code == code, (exc.code, code))
                exc.close()
            else:
                raise RuntimeError(f'expected {code}')

        status = get('status')
        coverage = get('coverage')
        check(coverage['referenced_objects'] == 5 and coverage['unavailable_objects'] == 4, 'object coverage')
        check(get('search?text=office+invoice&kind=ocr')['total'] == 2, 'root OCR scope')
        check(get('search?text=office+invoice&same_image=true') == correlated, 'correlation drift')
        expect_error('search?text=office+invoice&same_image=true&kind=body', 400)
        episode = status['epoch']
        item = next(m for m in get('media/' + anchor) if m['attachment']['hash'] == digest)
        check(item['selected'][0]['segments'][0]['start_ms'] == 20, 'segment')
        check(item['candidates'][0]['observation'] == 'model' and item['candidates'][0]['selected'], 'selection')
        match = get('search?text=audio&kind=voice')['hits'][0]
        check(match['evidence'][0]['object_hash'] == digest, 'wrong media evidence')
        media = f'media/{anchor}/{digest}'
        with client.open(urllib.request.Request(url + media, headers={'Range':'bytes=0-7'}), timeout=5) as response:
            check(response.status == 206 and response.read() == voice.read_bytes()[:8], 'range response')
        expect_error(f'media/{other}/{digest}', 404)
        expect_error(media, 416, {'Range':'bytes=999999-'})
        with client.open(url + 'events', timeout=10) as events:
            def read_notice():
                for _ in range(12):
                    raw = events.readline()
                    check(raw, 'SSE closed unexpectedly')
                    if raw.startswith(b'data:'):
                        return json.loads(raw[5:])
                raise RuntimeError('missing SSE notice')
            check(read_notice()['epoch'] == episode, 'stale initial event')
            process.send_signal(signal.SIGHUP)
            seen = read_notice()
            check(seen['rebuilding'] or seen['epoch'] != episode, 'missing rebuild event')
            part = inbox / 'one.part'
            part.write_bytes(message('third', 3))
            part.rename(inbox / 'one.jsonl')
            until = time.monotonic() + 20
            samples = 0
            while time.monotonic() < until:
                page = get('search?text=meeting')
                check(page['total'] in (2, 3) and page['total'] == sum(page['facets'].values()), 'inconsistent page')
                samples += 1
                if page['epoch'] != episode and page['total'] == 3:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError('new generation not published')
        check(not get('status')['rebuild_failed'], 'rebuild status')
        part.write_bytes(fact('online-name', 'name', handle='p', kind='nick', scope='global', name='李明'))
        part.rename(inbox / 'two.jsonl')
        until = time.monotonic() + 15
        while not get('names?text=liming'):
            check(time.monotonic() < until, 'name-only update not visible')
            time.sleep(.1)
        after_name = get('search?text=meeting')
        check(after_name['reader_cut'] == page['reader_cut'] and
              after_name['archive_cut'] == page['archive_cut'] + 1, 'name invalidated message reader')
        page = after_name
        with client.open(url + 'events', timeout=5) as events:
            current = read_notice()
            check(current['epoch'] == page['epoch'] and current['archive_head'] == page['archive_cut'],
                  'reconnecting without another write did not recover current view')
    finally:
        if process.poll() is None:
            process.send_signal(signal.SIGINT)
            try:
                process.wait(timeout=8)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
                raise
    check(archive('search', 'meeting')['total'] == 3, 'restart lost publication')
    audit = archive('audit-room', 'r')
    check(audit['messages'] == 3 and audit['placements'] == 5 and audit['issues'] == 0, 'room drift')
    archive('import', '-', data=fact('local', 'message', room='limited', sender='owner',
            time=10, order=10, text='meeting')
            + fact('member', 'name', handle='owner', kind='member', scope='limited', name='张明')
            + fact('other-member', 'name', handle='peer', kind='member', scope='r', name='张明')
            + fact('global', 'name', handle='contact', kind='nick', scope='global', name='张明'))
    process = subprocess.Popen([binary, '--root', root, 'serve', '--port', '0', '--room', 'limited'],
                               stderr=subprocess.PIPE, text=True)
    try:
        with selectors.DefaultSelector() as sel:
            sel.register(process.stderr, selectors.EVENT_READ)
            check(sel.select(20), 'restricted server startup timeout')
        url = process.stderr.readline().strip().split()[-1]
        check(url.startswith('http://127.0.0.1:'), 'missing local URL')
        check(get('status')['room'] == 'limited' and 'catalog' not in get('status'), 'unscoped status')
        scoped = get('search?text=meeting')
        check(scoped['total'] == 1 and scoped['facets'] == {'limited': 1}, 'scope or counts')
        check([p['handle'] for p in get('names?text=zhangming')] == ['owner'], 'unscoped names')
        check(get('search?text=office+invoice&same_image=true')['total'] == 0, 'unscoped image evidence')
        expect_error('search?text=meeting&room=r', 400)
        expect_error('search?text=meeting&relevance=true', 400)
        expect_error('coverage', 400)
        expect_error('timeline/r', 400)
        expect_error('context/' + anchor, 400)
        expect_error('media/' + anchor, 400)
        expect_error(media, 404)
    finally:
        if process.poll() is None:
            process.send_signal(signal.SIGINT)
            try:
                process.wait(timeout=8)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
                raise
    verify_startup_recovery(binary, base)
    print(f'PASS: media authorization, 206/416, timed transcript, SSE, SIGHUP, {samples} live queries, inbox catch-up, startup recovery and restart')


def verify_startup_recovery(binary, base):
    """Black-box LR06 checks: unavailable index path recovery without new input or SIGHUP,
    inbox progress during outage, room-scoped SSE recovery, and non-destructive corruption alerts."""
    root = base / 'recovery'
    inbox = base / 'recovery-inbox'
    inbox.mkdir()
    client = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def archive(*args, data=None):
        return json.loads(subprocess.run([binary, '--root', root, *args], check=True,
                          input=data, stdout=subprocess.PIPE, timeout=45).stdout)

    def fact(uid, stream, **payload):
        return (json.dumps(dict(uid=uid, producer='test', generation='one', account='demo',
                                record=uid, stream=stream, version=1, observed=1,
                                payload=payload)) + '\n').encode('utf-8')

    def read_notice(events):
        for _ in range(12):
            raw = events.readline()
            check(raw, 'SSE closed unexpectedly')
            if raw.startswith(b'data:'):
                return json.loads(raw[5:])
        raise RuntimeError('missing SSE notice')

    @contextmanager
    def start_server(*extra_args):
        proc = subprocess.Popen([binary, '--root', root, 'serve', '--port', '0', *extra_args],
                                stderr=subprocess.PIPE, text=True)
        try:
            url = None
            until = time.monotonic() + 20
            with selectors.DefaultSelector() as sel:
                sel.register(proc.stderr, selectors.EVENT_READ)
                while time.monotonic() < until:
                    ready = sel.select(max(0.1, until - time.monotonic()))
                    check(ready, 'server startup timeout')
                    line = proc.stderr.readline()
                    check(line, 'server exited before publishing local URL')
                    line = line.strip()
                    if line.startswith('Read-only local view: http://127.0.0.1:'):
                        url = line.split()[-1]
                        break
            check(url is not None, 'missing local URL')

            def get(path):
                with client.open(url + path, timeout=10) as response:
                    return json.load(response)

            def expect_error(path, code):
                try:
                    client.open(url + path, timeout=5).close()
                except urllib.error.HTTPError as exc:
                    check(exc.code == code, (exc.code, code))
                    exc.close()
                else:
                    raise RuntimeError(f'expected {code}')

            yield url, get, expect_error, proc
        finally:
            if proc.poll() is None:
                proc.send_signal(signal.SIGINT)
                try:
                    proc.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    raise

    def block_index_path():
        idx_root = root / 'indexes'
        if idx_root.is_dir():
            shutil.rmtree(idx_root)
        elif idx_root.exists():
            idx_root.unlink()
        # A regular file at root/indexes deterministically blocks directory creation across all UIDs.
        idx_root.write_bytes(b'blocked')
        return idx_root

    def wait_for(predicate, detail, limit=15):
        until = time.monotonic() + limit
        while time.monotonic() < until:
            if predicate():
                return
            time.sleep(0.1)
        raise RuntimeError(detail)

    archive('init', '--account', 'demo')
    archive('import', '-', data=(
        fact('r1', 'message', room='r', sender='p', time=1, order=1, text='meeting secret-note')
        + fact('r2', 'message', room='r', sender='p', time=2, order=2, text='meeting followup')
        + fact('l1', 'message', room='limited', sender='owner', time=3, order=3, text='meeting room-only')
        + fact('n1', 'name', handle='p', kind='nick', scope='global', name='李明')
        + fact('n2', 'name', handle='owner', kind='member', scope='limited', name='张明')
        + fact('n3', 'name', handle='peer', kind='member', scope='r', name='张明')
    ))

    # 1. Startup with unavailable search index path: timeline and names stay up, bounded backoff runs,
    #    and unblocking recovers automatically with SSE notification and zero new messages / SIGHUP.
    blocker = block_index_path()
    with start_server() as (url, get, expect_error, _proc):
        st = get('status')
        raw_status = json.dumps(st)
        for sensitive in (str(root), 'secret-note', '李明', '张明'):
            check(sensitive not in raw_status, f'sensitive detail leaked in status: {sensitive}')
        check(not st['search_available'] and st['indexed'] is None, st)
        check(st['names_available'], st)
        search_st = st['indexes']['search']
        names_st = st['indexes']['names']
        check(search_st['state'] == 'retrying' and search_st['retrying'] and not search_st['alert'], search_st)
        check(search_st['reason'] == 'path_unavailable' and search_st['failures'] >= 1, search_st)
        check(500 <= search_st['backoff_ms'] <= 30000 and search_st['next_retry_in_ms'] is not None, search_st)
        check(names_st['state'] == 'ready' and names_st['available'] and names_st['failures'] == 0, names_st)
        check(len(get('timeline/r')) == 2, 'timeline blocked during search outage')
        check([p['handle'] for p in get('names?text=liming')] == ['p'], 'names blocked during search outage')
        expect_error('search?text=meeting', 400)

        first_backoff = search_st['backoff_ms']
        time.sleep(0.75)
        st2 = get('status')
        check(st2['indexes']['search']['failures'] >= search_st['failures'] + 1, st2)
        check(st2['indexes']['search']['failures'] <= 4, f'busy-wait detected: {st2}')
        check(st2['indexes']['search']['backoff_ms'] > first_backoff, st2)

        with client.open(url + 'events', timeout=10) as events:
            initial = read_notice(events)
            check(not initial['search_available'] and initial['search_state'] == 'retrying', initial)
            check(initial['names_available'] and initial['names_state'] == 'ready', initial)
            blocker.unlink()
            recovered = read_notice(events)
            check(recovered['search_available'] and recovered['search_state'] == 'ready'
                  and recovered['indexed'] is not None, recovered)

        after = get('status')
        check(after['search_available'] and after['indexes']['search']['state'] == 'ready', after)
        check(after['indexes']['search']['failures'] == 0 and after['indexes']['search']['reason'] is None, after)
        check(after['indexes']['search']['next_retry_in_ms'] is None, after)
        check(get('search?text=meeting')['total'] == 3, 'recovered search missed messages')
        check(get('coverage')['archive_cut'] == after['archive_head'], 'coverage failed after recovery')

    # 2. Normal inbox archiving keeps advancing timeline while search index is unavailable,
    #    then auto-recovery indexes the newly archived message without further input.
    blocker = block_index_path()
    with start_server('--inbox', inbox) as (_url, get, expect_error, _proc):
        check(not get('status')['search_available'], 'expected blocked search')
        part = inbox / 'during-outage.part'
        part.write_bytes(fact('r3', 'message', room='r', sender='p', time=4, order=4, text='outage-delivery'))
        part.rename(inbox / 'during-outage.jsonl')
        wait_for(lambda: len(get('timeline/r')) == 3, 'inbox archiving stalled during search outage')
        check(not get('status')['search_available'], 'search should still be blocked')
        expect_error('search?text=outage-delivery', 400)
        blocker.unlink()
        wait_for(lambda: get('status')['search_available'], 'search did not auto-recover after inbox outage')
        check(get('search?text=outage-delivery')['total'] == 1, 'recovered index missed message archived during outage')

    # 3. Single-room restricted view: startup failure recovers without new input, pushes scoped SSE,
    #    and preserves strict room isolation in status, SSE, timeline, names, and search.
    blocker = block_index_path()
    with start_server('--room', 'limited') as (url, get, expect_error, _proc):
        st = get('status')
        check(st['room'] == 'limited' and not st['search_available'] and st['names_available'], st)
        check(st['indexes']['search']['state'] == 'retrying', st)
        for forbidden in ('catalog', 'archive_head', 'epoch', 'indexed', 'rejected_inputs', 'media_revision',
                          'readers', 'catalog_wal', 'archive_wal'):
            check(forbidden not in st, f'global key leaked in room status: {forbidden}')
        check(len(get('timeline/limited')) == 1, 'scoped timeline unavailable')
        expect_error('timeline/r', 400)
        check([p['handle'] for p in get('names?text=zhangming')] == ['owner'], 'scoped names drift')
        with client.open(url + 'events', timeout=10) as events:
            initial = read_notice(events)
            check(initial['room'] == 'limited' and not initial['search_available'], initial)
            for forbidden in ('catalog', 'archive_head', 'epoch', 'indexed', 'rejected_inputs', 'media_revision',
                          'readers', 'catalog_wal', 'archive_wal'):
                check(forbidden not in initial, f'global key leaked in room SSE: {forbidden}')
            blocker.unlink()
            recovered = read_notice(events)
            check(recovered['room'] == 'limited' and recovered['search_available']
                  and recovered['search_state'] == 'ready', recovered)
            for forbidden in ('catalog', 'archive_head', 'epoch', 'indexed', 'rejected_inputs', 'media_revision',
                          'readers', 'catalog_wal', 'archive_wal'):
                check(forbidden not in recovered, f'global key leaked in recovery SSE: {forbidden}')
        scoped = get('search?text=meeting')
        check(scoped['total'] == 1 and scoped['facets'] == {'limited': 1}, scoped)
        expect_error('search?text=meeting&room=r', 400)

    # 4. Major search index corruption alerts without deleting files or infinitely retrying/rebuilding.
    epoch = (root / 'catalog' / 'current').read_text(encoding='utf-8').strip()
    meta_path = root / 'indexes' / 'messages' / epoch / 'meta.json'
    check(meta_path.is_file(), f'missing index meta.json at {meta_path}')
    corrupt_bytes = b'{corrupt-meta-do-not-delete'
    meta_path.write_bytes(corrupt_bytes)
    with start_server() as (_url, get, expect_error, proc):
        st = get('status')
        search_st = st['indexes']['search']
        check(not st['search_available'] and st['names_available'], st)
        check(search_st['state'] == 'alert' and search_st['alert'] and not search_st['retrying'], search_st)
        check(search_st['reason'] == 'corrupt_index' and search_st['failures'] == 1, search_st)
        check(search_st['next_retry_in_ms'] is None and not st['rebuilding'], st)
        check('corrupt-meta-do-not-delete' not in json.dumps(st), 'raw corrupt file leaked in status')
        check(len(get('timeline/r')) == 3, 'timeline unavailable during corruption alert')
        check([p['handle'] for p in get('names?text=liming')] == ['p'], 'names unavailable during search corruption')
        expect_error('search?text=meeting', 400)
        time.sleep(1.2)
        st2 = get('status')
        check(st2['indexes']['search']['failures'] == 1 and not st2['rebuilding'], st2)
        check(meta_path.read_bytes() == corrupt_bytes, 'corrupt index file was modified or deleted')
        # Explicit operator SIGHUP rebuild can still publish a clean generation without deleting old files.
        proc.send_signal(signal.SIGHUP)
        wait_for(lambda: get('status')['search_available'] and not get('status')['rebuilding'],
                 'explicit SIGHUP rebuild did not clear search corruption alert')
        check(get('status')['indexes']['search']['state'] == 'ready', 'alert not cleared after rebuild')
        check(meta_path.read_bytes() == corrupt_bytes, 'old epoch files unexpectedly deleted')

    # 5. Major names corruption alerts independently while keeping search and timeline healthy.
    epoch = (root / 'catalog' / 'current').read_text(encoding='utf-8').strip()
    cat_db = root / 'catalog' / epoch / 'catalog.db'
    with sqlite3.connect(cat_db) as conn:
        conn.execute("UPDATE names SET name='{broken-name-json'")
        conn.commit()
    with start_server() as (_url, get, expect_error, proc):
        st = get('status')
        names_st = st['indexes']['names']
        check(st['search_available'] and not st['names_available'], st)
        check(st['indexes']['search']['state'] == 'ready', st)
        check(names_st['state'] == 'alert' and names_st['alert'] and not names_st['retrying'], names_st)
        check(names_st['failures'] == 1 and names_st['next_retry_in_ms'] is None, names_st)
        check('broken-name-json' not in json.dumps(st), 'raw catalog corruption leaked in status')
        check(get('search?text=meeting')['total'] == 3, 'search broken by names corruption')
        check(len(get('timeline/r')) == 3, 'timeline broken by names corruption')
        expect_error('names?text=liming', 400)
        time.sleep(1.2)
        check(get('status')['indexes']['names']['failures'] == 1, 'names corruption retried unexpectedly')
        proc.send_signal(signal.SIGHUP)
        wait_for(lambda: get('status')['names_available'] and not get('status')['rebuilding'],
                 'explicit SIGHUP rebuild did not clear names corruption alert')
        check([p['handle'] for p in get('names?text=liming')] == ['p'], 'names did not recover after rebuild')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as tmp:
        verify(Path(sys.argv[1]).resolve(strict=True), Path(tmp))
