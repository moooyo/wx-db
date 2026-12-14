"""Synthetic owner-local checks for streaming, publication, and inbox updates."""
import json
from pathlib import Path
import signal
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
    print(f'PASS: media authorization, 206/416, timed transcript, SSE, SIGHUP, {samples} live queries, inbox catch-up and restart')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as tmp:
        verify(Path(sys.argv[1]).resolve(strict=True), Path(tmp))
