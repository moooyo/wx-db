"""Exercise the offline reader, restricted routing and live scrub with synthetic inputs."""
from contextlib import contextmanager
import argparse
import base64
from email.parser import BytesHeaderParser
import json
from pathlib import Path
import selectors
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import zlib


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def png(pixel):
    def chunk(tag, data):
        return struct.pack('>I', len(data)) + tag + data + struct.pack('>I', zlib.crc32(tag + data))
    return (b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', 1, 1, 8, 0, 0, 0, 0))
            + chunk(b'IDAT', zlib.compress(bytes([0, pixel]))) + chunk(b'IEND', b''))


@contextmanager
def server(archive, *args):
    p = subprocess.Popen([*archive, 'serve', '--port', '0', *args], stderr=subprocess.PIPE)
    try:
        with selectors.DefaultSelector() as sel:
            sel.register(p.stderr, selectors.EVENT_READ)
            require(sel.select(20), 'startup timed out')
        line = p.stderr.readline().decode().strip()
        require(line.startswith('Read-only local view: http://127.0.0.1:'), line)
        yield line.split()[-1]
    finally:
        p.terminate()
        try:
            p.wait(timeout=10)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()
            raise
        p.stderr.close()


def get(url, path, code=200, headers=None):
    request = urllib.request.Request(url + path, headers=headers or {})
    try:
        response = urllib.request.urlopen(request, timeout=15)
    except urllib.error.HTTPError as error:
        response = error
    with response:
        data = response.read()
        require(response.code == code, (path, response.code, data[:150]))
        if code != 200:
            return None
        require(response.headers['Cache-Control'] == 'no-store', path)
        require("default-src 'none'" in response.headers['Content-Security-Policy'], path)
        if path.startswith('article-image/'):
            require(response.headers['Content-Type'] == 'image/png' and
                    response.headers['X-Content-Type-Options'] == 'nosniff', path)
            return data
        return data if path == 'articles' else json.loads(data)


def verify(binary, base, browser=None):
    root, source = base / 'main', base / 'page'
    archive = [binary, '--root', root]

    def call(*args, data=None, owner=archive, fail=False):
        result = subprocess.run([*owner, *args], input=data, capture_output=True, timeout=45)
        require(bool(result.returncode) == fail, (args, result.stderr))
        return json.loads(result.stdout)

    def capture(order, body, publication='post', extra=''):
        source.write_text(f'<h1 id="activity-name">Post {order}</h1>'
                          f'<div id="js_content">{body}</div>{extra}', encoding='utf-8')
        return call('import-html', source, '--publisher', 'press', '--publication', publication,
                    '--capture', f'c{order}', '--observed-ms', str(order * 100), '--attested-full',
                    '--editorial-order', str(order))

    call('init', '--account', 'demo')
    msg = dict(uid='chat', record='chat', producer='test', generation='one', account='demo',
               stream='message', version=1, observed=1,
               payload=dict(room='r', sender='p', time=1, order=1, text='chatonly'))
    call('import', '-', data=(json.dumps(msg) + '\n').encode())
    first = capture(1, '<p>oldedition</p>')
    current = capture(2, '<p>离线阅读 Rustnotes &lt;strong&gt;literal&lt;/strong&gt; '
                      '<a href="https://example.invalid/link">saved label</a></p>'
                      '<img data-src="https://example.invalid/image" alt="first">'
                      '<img data-src="https://example.invalid/image" alt="second">')
    preview = capture(3, 'previewonly', extra='<div id="js_pay_area">Preview only</div>')
    capture(4, 'previewonly', 'another', '<div id="js_pay_area">Preview only</div>')
    uid = current['uid']
    slots = [i['slot'] for i in call('read-capture', uid)['illustrations']]
    require(len(slots) == 2, slots)
    source.write_bytes(png(42))
    digest = call('bind-illustration', uid, slots[0], source, '--observed-ms', '600')['hash']
    page = call('article-search', '离线 Rustnotes')
    require(page['total'] == 1 and page['hits'][0]['uid'] == uid and page['excluded'] == 1, page)
    for text in ('previewonly', 'oldedition', 'chatonly'):
        require(not call('article-search', text)['total'], text)
    require(not call('search', 'Rustnotes')['total'], 'article leaked into chat')
    require(call('search', 'chatonly')['total'] == 1, 'chat missing')
    read = f'article-read/{uid}'
    image = f'article-image/{uid}/{urllib.parse.quote(slots[0])}/{digest}'
    paths = ['articles', 'article-search', read, image]
    with server(archive, '--room', 'r') as url:
        for path in paths:
            get(url, path, 404)
        require('scrub' not in get(url, 'status'), 'restricted maintenance data')
    with server(archive) as url:
        require(b'<!doctype html>' in get(url, 'articles').lower(), 'missing article page')
        get(url, 'articles', 403, {'Origin': 'https://example.invalid'})
        require(get(url, 'article-search?publisher=press')['total'] == 1, 'publisher')
        require(get(url, 'article-search?publisher=other')['total'] == 0, 'publisher mismatch')
        view = get(url, read)
        require(view['history']['selected'] == uid and len(view['history']['captures']) == 3, view)
        require(not view['resources_available'] and 'example.invalid' not in json.dumps(view), view)
        require(get(url, 'article-read/' + first['uid'])['document']['title'] == 'Post 1', 'history')
        require(get(url, 'article-read/' + preview['uid'])['history']['selected'] == uid, 'preview')
        require(get(url, image) == png(42), 'image changed')
        for path in (image.replace(uid, first['uid']), image.replace(digest, current['raw_hash']),
                     f'article-image/{uid}/{slots[1]}/{digest}', f'article-image/{uid}/html/{digest}'):
            get(url, path, 404)
        if browser:
            subprocess.run(['node', Path(__file__).with_suffix('.cjs'), url, browser],
                           check=True, timeout=75)
    # Close the second occurrence with a distinct image, then exercise both restore paths.
    source.write_bytes(png(17))
    call('bind-illustration', uid, slots[1], source, '--observed-ms', '700')
    saved = base / 'saved.mhtml'
    if browser:
        subprocess.run(['node', Path(__file__).with_suffix('.cjs'), '--save-page', browser, source, saved],
                       check=True, timeout=45)
    else:
        html = ('<div id="js_content"><p>网页归档 chromiumfixture</p>'
                '<img src="https://example.invalid/image"><img src="https://example.invalid/image"></div>')
        saved.write_bytes(('MIME-Version: 1.0\r\nContent-Type: multipart/related; type="text/html"; boundary="part"\r\n\r\n'
                           '--part\r\nContent-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n'
                           'Content-Location: https://example.invalid/post\r\n\r\n' + base64.b64encode(html.encode()).decode() +
                           '\r\n--part\r\nContent-Type: image/png\r\nContent-Transfer-Encoding: base64\r\n'
                           'Content-Location: https://example.invalid/image\r\n\r\n' +
                           base64.b64encode(png(17)).decode() + '\r\n--part--\r\n').encode())
    package = call('import-html', saved, '--mhtml', '--publisher', 'press', '--publication', 'saved',
                   '--capture', 'packaged', '--observed-ms', '99', '--attested-full', '--editorial-order', '1')
    require([pos['status'] for pos in package['positions']] == ['matched', 'matched'], package)
    require(call('article-search', '网页归档 chromiumfixture')['hits'][0]['uid'] == package['uid'], package)
    # Change only the MIME envelope. Repeated saves are two pieces of evidence,
    # not two incompatible editorial revisions or two search hits.
    raw = saved.read_bytes()
    boundary = BytesHeaderParser().parsebytes(raw).get_boundary().encode('ascii')
    other = base / 'second.mhtml'
    other.write_bytes(raw.replace(b'boundary="' + boundary + b'"', b'boundary="second-boundary"')
                      .replace(b'\n--' + boundary, b'\n--second-boundary'))
    repeated = call('import-html', other, '--mhtml', '--publisher', 'press', '--publication', 'saved',
                    '--capture', 'packed-again', '--observed-ms', '100', '--attested-full', '--editorial-order', '1')
    history = call('article-history', 'press', 'saved')
    selected = history['selected']
    require(repeated['raw_hash'] == package['raw_hash'] and repeated['container_hash'] != package['container_hash']
            and not history['conflict'] and len(history['captures']) == 2
            and selected in (repeated['uid'], package['uid']), history)
    require([h['uid'] for h in call('article-search', 'chromiumfixture')['hits']] == [selected], history)
    call('scrub', '--limit', '1')
    bundle, repo, key = base / 'bundle', base / 'repo', base / 'age-key'
    call('backup', bundle)
    subprocess.run(['age-keygen', '-o', key], check=True, capture_output=True, timeout=15)
    point = call('protect', repo, '--identity', key)['point']
    tools = Path(__file__).resolve().parent
    facts = subprocess.check_output([*archive, 'export'], timeout=15)
    for reader in (['read_bundle.py', bundle, '--require-complete'],
                   ['read_repository.py', repo, point, '--identity', key, '--work-dir', base]):
        checked = subprocess.check_output([sys.executable, '-I', '-B', tools / reader[0], *reader[1:]], timeout=45)
        require(checked == facts, 'independent reader changed packaged evidence')
    for mode, args in [('restore', [bundle]), ('restore-point', [repo, point, '--identity', key])]:
        copy = [binary, '--root', base / mode]
        call(mode, *args, owner=copy)
        require(call('status', owner=copy)['scrub']['progress']['cycle'] == 0, mode)
        require(call('article-search', owner=copy)['hits'][0]['uid'] == uid, mode)
        original = subprocess.check_output([*copy, 'object', package['container_hash']], timeout=15)
        require(saved.read_bytes() == original, 'lost original MHTML')
        require(subprocess.check_output([*copy, 'object', repeated['container_hash']], timeout=15)
                == other.read_bytes(), 'lost second MHTML')
        require(call('article-history', 'press', 'saved', owner=copy) == history, 'changed history')
        with server(copy) as url:
            reading = get(url, 'article-read/' + package['uid'])
            require(reading['resources_available'] and len(reading['illustrations']) == 2, 'package incomplete')
            for pos in reading['illustrations']:
                path = f"article-image/{package['uid']}/{pos['slot']}/{pos['hash']}"
                require(get(url, path) == png(17), 'restored package image differs')
            require(get(url, read)['resources_available'] and get(url, image) == png(42), mode)
    with server(archive, '--scrub-interval', '1') as url:
        require(get(url, 'article-search')['total'] == 2, 'cold browse')
        store = root / 'objects'
        parked = base / 'parked'
        store.rename(parked)
        try:
            require(not get(url, 'status')['scrub']['store_available'], 'store still available')
            get(url, 'article-search', 400)
            get(url, read, 404)
            require(get(url, 'search?text=chatonly')['total'] == 1, 'offline store blocked chat')
            time.sleep(1.2)
            require(get(url, 'status')['scrub']['quarantined'] == 0, 'offline false positives')
        finally:
            parked.rename(store)
        require(get(url, 'article-search')['total'] == 2, 'store return')
        for h in (digest, current['document_hash']):
            file = root / 'objects' / h[:2] / h
            file.write_bytes(bytes(file.stat().st_size))
            if h == digest:
                get(url, image, 404)
        get(url, image, 404)
        deadline = time.monotonic() + 15
        while get(url, 'status')['scrub']['quarantined'] != 2:
            require(time.monotonic() < deadline, 'timed scrub stalled')
            time.sleep(0.1)
        get(url, read, 404)
        require([hit['uid'] for hit in get(url, 'article-search')['hits']] == [selected],
                'demoted to older capture or lost healthy package')
        require(get(url, 'search?text=chatonly')['total'] == 1, 'chat unavailable')
    require(call('scrub', fail=True)['status']['quarantined'] == 2, 'quarantine not durable')
    print('PASS: offline search, history, MHTML, scoped images, independent readers, both restores, room isolation and live scrub')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--browser', type=Path, help='Chromium executable; requires Node and playwright-core')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        verify(args.binary.resolve(), Path(directory), args.browser)
