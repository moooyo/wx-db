"""Read a trusted, local V3 bundle without wx-db. Output is raw JSONL, not a filtered export."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import sqlite3
import sys
import uuid

BUNDLE_FORMAT = 'wx-archive-bundle-3'
ARCHIVE_MAGIC = 0x57584442
ARCHIVE_SCHEMA = 3
MANIFEST_KEYS = {
    'format',
    'manifest_id',
    'source_incarnation',
    'created_at_ms',
    'complete',
    'database',
    'inventory',
}
INVENTORY_KEYS = {
    'archive',
    'account',
    'cut',
    'object_revision',
    'coverage_revision',
    'objects',
    'missing',
}
OBJECT_KEYS = {'hash', 'bytes'}
HASH_RE = re.compile(r'[a-f0-9]{64}')


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def is_exact_int(value):
    return isinstance(value, int) and not isinstance(value, bool)


def valid_name(value):
    return (isinstance(value, str) and value.strip() and len(value.encode()) <= 512
            and not any(ord(c) < 32 or 127 <= ord(c) <= 159 for c in value))


def require_uuid(value, label):
    require(isinstance(value, str), f'invalid {label}')
    try:
        parsed = uuid.UUID(value)
    except ValueError as err:
        raise ValueError(f'invalid {label}') from err
    require(str(parsed) == value, f'non-canonical {label}')


def require_object_spec(spec, label):
    require(isinstance(spec, dict) and set(spec.keys()) == OBJECT_KEYS, f'invalid {label}')
    require(isinstance(spec['hash'], str) and HASH_RE.fullmatch(spec['hash']) is not None,
            f'invalid {label} hash')
    require(is_exact_int(spec['bytes']) and spec['bytes'] >= 0, f'invalid {label} size')


def verify(path, expected):
    require(path.is_file() and not path.is_symlink(), f'missing object: {path.name}')
    require(path.stat().st_size == expected['bytes'], 'size mismatch')
    digest = hashlib.sha256()
    with path.open('rb') as f:
        for chunk in iter(lambda: f.read(65536), b''):
            digest.update(chunk)
    require(digest.hexdigest() == expected['hash'], 'content mismatch')


def validate_manifest(manifest):
    require(isinstance(manifest, dict) and set(manifest.keys()) == MANIFEST_KEYS,
            'invalid manifest structure')
    require(manifest['format'] == BUNDLE_FORMAT, 'unsupported format')
    require_uuid(manifest['manifest_id'], 'manifest_id')
    require_uuid(manifest['source_incarnation'], 'source_incarnation')
    require(is_exact_int(manifest['created_at_ms']) and manifest['created_at_ms'] > 0,
            'invalid created_at_ms')
    require(isinstance(manifest['complete'], bool), 'invalid complete flag')
    require_object_spec(manifest['database'], 'database')

    inv = manifest['inventory']
    require(isinstance(inv, dict) and set(inv.keys()) == INVENTORY_KEYS,
            'invalid inventory structure')
    require_uuid(inv['archive'], 'archive uid')
    require(valid_name(inv['account']), 'invalid account')
    require(is_exact_int(inv['cut']) and inv['cut'] >= 0, 'invalid cut')
    require(is_exact_int(inv['object_revision']) and inv['object_revision'] >= 0,
            'invalid object_revision')
    require(is_exact_int(inv['coverage_revision'])
            and 0 <= inv['coverage_revision'] <= inv['cut'],
            'invalid coverage_revision')
    require(isinstance(inv['objects'], list), 'invalid objects list')
    for item in inv['objects']:
        require_object_spec(item, 'inventory object')
    require(isinstance(inv['missing'], list) and all(isinstance(h, str) for h in inv['missing']),
            'invalid missing list')
    require(manifest['complete'] == (len(inv['missing']) == 0),
            'completeness flag does not match missing inventory')
    return inv


def verify_bundle(root, require_complete=False):
    require(root.is_dir() and not root.is_symlink(), 'expected a bundle directory')
    manifest_path = root / 'manifest.json'
    require(manifest_path.is_file() and not manifest_path.is_symlink(), 'missing manifest')
    manifest = json.loads(manifest_path.read_text(encoding='utf-8'))
    inv = validate_manifest(manifest)

    facts = root / 'facts.sqlite'
    verify(facts, manifest['database'])
    db = sqlite3.connect(facts.resolve().as_uri() + '?mode=ro&immutable=1', uri=True)
    try:
        db.execute('PRAGMA trusted_schema=OFF')
        require(db.execute('PRAGMA application_id').fetchone() == (ARCHIVE_MAGIC,),
                'wrong application')
        require(db.execute('PRAGMA user_version').fetchone() == (ARCHIVE_SCHEMA,),
                'wrong schema')
        require(db.execute('PRAGMA integrity_check(1)').fetchone() == ('ok',),
                'snapshot integrity check failed')
        bindings = {
            (prod, gen): (ns, sc)
            for prod, gen, ns, sc in db.execute(
                'SELECT producer, generation, namespace, source_schema FROM source_bindings'
            )
        }
        require(
            db.execute('SELECT singleton, uid, account, incarnation FROM identity').fetchall()
            == [(1, inv['archive'], inv['account'], manifest['source_incarnation'])],
            'identity mismatch',
        )
        require(
            db.execute('SELECT singleton, revision FROM object_revisions').fetchall()
            == [(1, inv['object_revision'])],
            'object_revision mismatch',
        )
        require(
            db.execute('SELECT COALESCE(MAX(seq),0) FROM facts').fetchone() == (inv['cut'],),
            'cut mismatch',
        )
        require(
            db.execute("SELECT COALESCE(MAX(seq),0) FROM facts WHERE stream='coverage'").fetchone()
            == (inv['coverage_revision'],),
            'coverage_revision mismatch',
        )

        rows = db.execute('SELECT hash, bytes, revision FROM objects ORDER BY hash').fetchall()
        expected = []
        revisions = []
        for digest, size, rev in rows:
            require(isinstance(digest, str) and HASH_RE.fullmatch(digest) is not None,
                    'invalid object name')
            require(is_exact_int(size) and size >= 0, 'invalid object size')
            require(is_exact_int(rev) and 1 <= rev <= inv['object_revision'],
                    'object revision out of range')
            expected.append({'hash': digest, 'bytes': size})
            revisions.append(rev)
        require(expected == inv['objects'], 'object inventory mismatch')
        require(
            len(revisions) == inv['object_revision']
            and sorted(revisions) == list(range(1, inv['object_revision'] + 1)),
            'non-contiguous object revisions',
        )

        objects_dir = root / 'objects'
        if objects_dir.exists() or objects_dir.is_symlink():
            require(objects_dir.is_dir() and not objects_dir.is_symlink(),
                    'unexpected objects directory')
        for item in expected:
            digest = item['hash']
            shard = objects_dir / digest[:2]
            require(shard.is_dir() and not shard.is_symlink(), 'unexpected object shard')
            verify(shard / digest, item)

        present = {item['hash'] for item in expected}
        declared = set()
        latest_coverage = 0
        for seq, uid, producer, generation, stream, record, version, observed, raw in db.execute(
            'SELECT seq, uid, producer, generation, stream, record, version, observed, raw '
            'FROM facts ORDER BY seq'
        ):
            require(isinstance(raw, bytes) and b'\n' not in raw and b'\r' not in raw,
                    'invalid raw fact bytes')
            row = json.loads(raw)
            require(isinstance(row, dict) and isinstance(row.get('payload'), dict),
                    'invalid envelope')
            require(
                row.get('uid') == uid
                and row.get('account') == inv['account']
                and row.get('producer') == producer
                and row.get('generation') == generation
                and row.get('stream') == stream
                and row.get('record') == record
                and is_exact_int(row.get('version')) and row.get('version') == version
                and is_exact_int(row.get('observed')) and row.get('observed') == observed,
                'invalid envelope',
            )
            src_ns = row.get('source_namespace')
            src_sc = row.get('source_schema_version')
            require((src_ns is None) == (src_sc is None), 'incomplete source binding')
            ns = 'default' if src_ns is None else src_ns
            sc = 'v1' if src_sc is None else src_sc
            require(all(valid_name(x) for x in (uid, producer, generation, stream, record, ns, sc))
                    and version > 0, 'invalid identifiers or version')
            serial, prior = row.get('producer_seq'), row.get('prior_uid')
            if serial is not None:
                require(is_exact_int(serial) and 0 < serial < 2**63
                        and (version > 1) == (prior is not None), 'invalid observation lineage')
            if prior is not None:
                require(serial is not None and valid_name(prior) and prior != uid,
                        'invalid predecessor')
            require(bindings.get((producer, generation)) == (ns, sc),
                    'source binding mismatch')
            if stream == 'coverage':
                latest_coverage = seq
            if stream in ('attachment', 'statement'):
                h = row['payload'].get('hash')
                if isinstance(h, str):
                    declared.add(h)

        require(latest_coverage == inv['coverage_revision'], 'coverage fact mismatch')
        require(sorted(declared - present) == inv['missing'], 'missing inventory mismatch')
    finally:
        db.close()

    if require_complete:
        require(manifest['complete'], 'incomplete snapshot is not a complete backup cut')
    return manifest


def export(root, require_complete=False):
    manifest = verify_bundle(root, require_complete=require_complete)
    inv = manifest['inventory']
    facts = root / 'facts.sqlite'
    db = sqlite3.connect(facts.resolve().as_uri() + '?mode=ro&immutable=1', uri=True)
    try:
        db.execute('PRAGMA trusted_schema=OFF')
        for (raw,) in db.execute('SELECT raw FROM facts ORDER BY seq'):
            sys.stdout.buffer.write(raw + b'\n')
        if not manifest['complete']:
            print(
                f"Warning: incomplete snapshot (not a complete backup cut): "
                f"{len(inv['missing'])} declared object(s) missing at cut {inv['cut']}",
                file=sys.stderr,
            )
    finally:
        db.close()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('bundle', type=Path)
    parser.add_argument(
        '--require-complete',
        action='store_true',
        help='Fail if any declared object references are missing at this cut',
    )
    parsed = parser.parse_args()
    export(parsed.bundle, require_complete=parsed.require_complete)
