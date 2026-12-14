"""Black-box local qualification against synthetic inputs; no deployment or live sources."""
import argparse
from contextlib import contextmanager
import json
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import urllib.parse
import urllib.request

BASE = Path(__file__).resolve().parent.parent


def check(condition, message):
    if not condition:
        raise RuntimeError(message)


def archive(binary, root, *args):
    output = subprocess.run([binary, '--root', root, *args], stdout=subprocess.PIPE,
                            timeout=90, check=True).stdout
    return json.loads(output)


@contextmanager
def server(binary, root, inbox):
    proc = subprocess.Popen([binary, '--root', root, 'serve', '--port', '0', '--inbox', inbox],
                            stderr=subprocess.PIPE, text=True)
    try:
        import selectors
        with selectors.DefaultSelector() as sel:
            sel.register(proc.stderr, selectors.EVENT_READ)
            check(sel.select(30), 'local server did not start')
        prefix = 'Read-only local view: '
        line = proc.stderr.readline().strip()
        check(line.startswith(prefix + 'http://127.0.0.1:'), line)
        yield line[len(prefix):]
    finally:
        if proc.poll() is None:
            proc.send_signal(signal.SIGINT)
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


def verify(binary):
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        src, bundle, restored = [work / name for name in ('source', 'bundle', 'restored')]
        demo = BASE / 'tests/fixtures/demo.jsonl'
        archive(binary, src, 'init', '--account', 'sample')
        archive(binary, src, 'import', demo)
        before = archive(binary, src, 'search', 'iPhone手')
        check(before['total'] == 1, 'unexpected hit count')
        handle = before['hits'][0]['root']['handle']
        original = archive(binary, src, 'context', handle)
        point = archive(binary, src, 'backup', bundle)
        src.rename(work / 'unavailable')
        check(point['complete'] and point == archive(binary, src, 'verify-bundle', bundle),
              'bundle verification did not reproduce the recovery point')
        plain = subprocess.run([sys.executable, '-I', BASE / 'tools/read_bundle.py', bundle],
                               check=True, timeout=60, stdout=subprocess.PIPE).stdout
        check(plain == demo.read_bytes(), 'portable reader did not preserve raw facts')
        archive(binary, restored, 'restore', bundle)
        after = archive(binary, restored, 'search', 'iPhone手')
        check(before['hits'] == after['hits'], 'restore changed hits')
        check(before['facets'] == after['facets'], 'restore changed counts')
        check(archive(binary, restored, 'context', handle) == original, 'restore changed context')
        inbox = work / 'inbox'
        inbox.mkdir()
        with server(binary, restored, inbox) as base:
            client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            def get(path):
                with client.open(base + path, timeout=10) as r:
                    return json.load(r)
            check(get('status')['catalog']['messages'] == 2, 'status mismatch')
            page = get('search?' + urllib.parse.urlencode({'text': 'iPhone手'}))
            check(page == after, 'CLI/HTTP query results differ')
            check(get('context/' + handle) == original, 'CLI/HTTP contexts differ')
            check(get('names?text=zhangming')[0]['handle'] == 'peer', 'name lookup mismatch')
            (inbox / 'bad.jsonl').write_text('not a fact\n', encoding='utf-8')
            pending = inbox / 'batch.part'
            update = json.loads(demo.read_text(encoding='utf-8').splitlines()[0])
            update.update(uid='sample:updated', version=2)
            update['payload']['text'] = '明天开会'
            pending.write_text(json.dumps(update) + '\n', encoding='utf-8')
            pending.rename(inbox / 'good.jsonl')
            deadline = time.monotonic() + 12
            while time.monotonic() < deadline:
                status = get('status')
                if status['archive_head'] == 4 and status['rejected_inputs'] == 1:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError('inbox did not advance past rejected file')
            check(get('search?' + urllib.parse.urlencode({'text':'开会'}))['total'] == 1, 'new text missing')
            check(get('search?' + urllib.parse.urlencode({'text':'iPhone手'}))['total'] == 0, 'obsolete text remains')
        print('PASS: append -> search -> context -> backup -> independent reader -> restore -> CLI/HTTP -> inbox catch-up')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    verify(parser.parse_args().binary.resolve(strict=True))
