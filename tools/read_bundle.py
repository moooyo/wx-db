"""Read a trusted, local V2 bundle without wx-db. Output is raw JSONL, not a filtered export."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import sqlite3
import sys


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def verify(path, expected):
    require(path.is_file() and not path.is_symlink(), f"missing object: {path.name}")
    require(path.stat().st_size == expected['bytes'], 'size mismatch')
    digest = hashlib.sha256()
    with path.open('rb') as f:
        for chunk in iter(lambda: f.read(65536), b''):
            digest.update(chunk)
    require(digest.hexdigest() == expected['hash'], 'content mismatch')


def export(root):
    manifest = json.loads((root / 'manifest.json').read_text(encoding='utf-8'))
    require(manifest['format'] == 'wx-archive-bundle-2', 'unsupported format')
    facts = root / 'facts.sqlite'
    verify(facts, manifest['database'])
    inv = manifest['inventory']
    db = sqlite3.connect(facts.resolve().as_uri() + '?mode=ro&immutable=1', uri=True)
    try:
        db.execute('PRAGMA trusted_schema=OFF')
        require(db.execute('PRAGMA application_id').fetchone() == (0x57584442,), 'wrong application')
        require(db.execute('PRAGMA user_version').fetchone() == (2,), 'wrong schema')
        require(db.execute('SELECT uid, account FROM identity').fetchall() ==
                [(inv['archive'], inv['account'])], 'identity mismatch')
        require(db.execute('SELECT COALESCE(MAX(seq),0) FROM facts').fetchone() ==
                (inv['cut'],), 'cut mismatch')
        expected = [{'hash': h, 'bytes': n} for h, n in db.execute('SELECT hash,bytes FROM objects ORDER BY hash')]
        require(expected == inv['objects'], 'object inventory mismatch')
        for item in expected:
            digest = item['hash']
            require(re.fullmatch('[a-f0-9]{64}', digest), 'invalid object name')
            verify(root / 'objects' / digest[:2] / digest, item)
        for uid, raw in db.execute('SELECT uid,raw FROM facts ORDER BY seq'):
            row = json.loads(raw)
            require(row['uid'] == uid and row['account'] == inv['account'], 'invalid envelope')
            sys.stdout.buffer.write(raw + b'\n')
        if inv['missing']:
            print(f"Warning: {len(inv['missing'])} declared object(s) missing at this cut", file=sys.stderr)
    finally:
        db.close()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('bundle', type=Path)
    export(parser.parse_args().bundle)
