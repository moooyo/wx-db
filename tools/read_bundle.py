"""Read a trusted, local V4 bundle without wx-db. Output is raw JSONL, not a filtered export."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import sqlite3
import sys
import uuid

BUNDLE_FORMAT = 'wx-archive-bundle-6'
ARCHIVE_MAGIC = 0x57584442
ARCHIVE_SCHEMA = 6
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
    'resource_positions',
    'resource_gaps',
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
    require(is_exact_int(inv['resource_positions']) and inv['resource_positions'] >= 0
            and isinstance(inv['resource_gaps'], list), 'invalid resource inventory')
    require(manifest['complete'] == (not inv['missing'] and not inv['resource_gaps']),
            'completeness flag does not match missing inventory')
    return inv


def resource_claims(row):
    """Interpret the resource contract independently of the application and Catalog."""
    payload, stream = row['payload'], row['stream']
    if stream in ('attachment', 'statement'):
        require('resources' not in payload, 'unexpected second resource contract')
        slot, role = ((payload.get('slot'), payload.get('role')) if stream == 'attachment'
                      else ('statement', 'original'))
        h = payload.get('hash')
        if not (valid_name(slot) and valid_name(role) and isinstance(h, str) and HASH_RE.fullmatch(h)):
            return False, [], None
        return True, [(slot, 'root', role, 'source', h, None)], None
    if stream == 'resource_binding':
        require(set(payload) == {'owner', 'slot', 'hash'} and valid_name(payload['owner'])
                and payload['owner'] != row['uid'] and valid_name(payload['slot'])
                and isinstance(payload['hash'], str) and HASH_RE.fullmatch(payload['hash']),
                'invalid binding')
        return True, [], (payload['owner'], payload['slot'], payload['hash'])
    if 'resources' not in payload:
        known = stream in ('message', 'name', 'coverage', 'derivation', 'selection',
                           'ledger_decision', 'decision')
        return known, [], None
    r = payload['resources']
    require(isinstance(r, dict) and set(r) == {'version', 'complete', 'items'}
            and is_exact_int(r['version']) and r['version'] == 1 and isinstance(r['complete'], bool)
            and isinstance(r['items'], list) and len(r['items']) <= 4096, 'invalid resource contract')
    entries, slots = [], set()
    for item in r['items']:
        fields = ('slot', 'node', 'role', 'representation')
        require(isinstance(item, dict) and set(item) <= {*fields, 'hash', 'bytes'}
                and all(valid_name(item.get(k)) for k in fields)
                and item['slot'] not in slots, 'invalid resource coordinates')
        slots.add(item['slot'])
        h, n = item.get('hash'), item.get('bytes')
        require(h is None or (isinstance(h, str) and HASH_RE.fullmatch(h)), 'invalid expected hash')
        require(n is None or (is_exact_int(n) and 0 <= n < 2**63), 'invalid expected length')
        entries.append((*(item[k] for k in fields), h, n))
    return r['complete'], entries, None


def open_snapshot(facts):
    db = sqlite3.connect(facts.resolve().as_uri() + '?mode=ro&immutable=1', uri=True)
    db.execute('PRAGMA trusted_schema=OFF')
    return db


def lookup_published_size(db, digest_hex):
    row = db.execute(
        'SELECT p.bytes FROM blob_identities b '
        'JOIN blob_publications p USING(blob_id) WHERE b.digest=?',
        (bytes.fromhex(digest_hex),),
    ).fetchone()
    return None if row is None else row[0]


def verify_snapshot_header(db, archive, account, incarnation, cut, object_revision, coverage_revision, *,
                           salvage=False):
    require(db.execute('PRAGMA application_id').fetchone() == (ARCHIVE_MAGIC,),
            'wrong application')
    require(db.execute('PRAGMA user_version').fetchone() == (ARCHIVE_SCHEMA,),
            'wrong schema')
    require(db.execute('PRAGMA integrity_check(1)').fetchone() == ('ok',),
            'snapshot integrity check failed')
    require(
        db.execute('SELECT singleton, uid, account, incarnation FROM identity').fetchall()
        == [(1, archive, account, incarnation)],
        'identity mismatch',
    )
    require(
        db.execute('SELECT singleton, revision FROM object_revisions').fetchall()
        == [(1, object_revision)],
        'object_revision mismatch',
    )
    require(
        db.execute('SELECT COALESCE(MAX(seq),0) FROM facts').fetchone() == (cut,),
        'cut mismatch',
    )
    require(
        db.execute("SELECT COALESCE(MAX(seq),0) FROM facts WHERE stream='coverage'").fetchone()
        == (coverage_revision,),
        'coverage_revision mismatch',
    )
    require(db.execute('SELECT digest, bytes, owner_uid, slot FROM incoming_claims LIMIT 1').fetchone() is None,
            'unexpected partial in snapshot')
    require(db.execute('SELECT token, source, digest, bytes, ticket FROM install_intents LIMIT 1').fetchone() is None,
            'unresolved publication intent')
    require(db.execute('SELECT 1 FROM blob_publications p LEFT JOIN local_copies c USING(blob_id) '
                       'WHERE c.blob_id IS NULL OR c.generation <> 1 OR c.version <> 1 LIMIT 1').fetchone() is None,
            'missing local copy metadata')
    require(db.execute("SELECT count(*) FROM sqlite_schema WHERE type='trigger' AND name IN "
                       "('first_copy','copy_blocked','copy_changed','copy_verified','health_changed')").fetchone() == (5,),
            'missing local copy guard')
    require(db.execute('SELECT singleton,health_revision,cycle,through,cursor,faults,errors,checked_ms '
                       'FROM maintenance').fetchall() == [(1, 0, 0, 0, 0, 0, 0, 0)],
            'unexpected source maintenance state')
    if salvage:
        require(db.execute("SELECT 1 FROM quarantined_objects WHERE ticket <> 'omitted:'||blob_id "
                           "OR reason NOT IN ('missing','damaged') LIMIT 1").fetchone() is None,
                'invalid salvage omission')
    else:
        require(db.execute('SELECT blob_id, reason, ticket FROM quarantined_objects LIMIT 1').fetchone() is None,
                'snapshot contains quarantined originals')
    require(db.execute('PRAGMA foreign_key_check').fetchone() is None, 'invalid foreign key')
    for table in ('blob_identities', 'blob_publications', 'resource_declarations', 'resource_bindings'):
        for op in ('update', 'delete'):
            require(db.execute("SELECT 1 FROM sqlite_schema WHERE type='trigger' AND tbl_name=? AND name=?",
                               (table, f'{table}_{op}')).fetchone(), 'missing vault immutability guard')
    require(db.execute('SELECT 1 FROM blob_identities b '
                       'WHERE NOT EXISTS(SELECT 1 FROM blob_publications p WHERE p.blob_id=b.blob_id) '
                       'AND NOT EXISTS(SELECT 1 FROM resource_declarations d WHERE d.expected_blob=b.blob_id) '
                       'AND NOT EXISTS(SELECT 1 FROM resource_bindings e WHERE e.blob_id=b.blob_id) LIMIT 1'
                       ).fetchone() is None, 'orphaned content identity')


class ResourceCheck:
    def __init__(self, db, sizes, fail_fast=False):
        self.db = db
        self.size_of = sizes.get if isinstance(sizes, dict) else sizes
        self.fail_fast = fail_fast
        self.missing, self.gaps = set(), set()
        self.positions = self.bindings = 0

    def gap(self, owner, slot, reason):
        if self.fail_fast:
            raise ValueError(f'resource gap: {reason}')
        self.gaps.add((owner, slot or '', reason))

    def missing_object(self, digest):
        if self.fail_fast:
            raise ValueError('missing published object')
        self.missing.add(digest)

    def observe(self, seq, row):
        uid = row['uid']
        complete, entries, binding = resource_claims(row)
        if not complete:
            self.gap(uid, None, 'incomplete_inventory')
        for entry in entries:
            self.positions += 1
            slot, _, _, _, h, n = entry
            stored = self.db.execute(
                'SELECT d.slot,d.node,d.role,d.representation,b.digest,d.expected_bytes '
                'FROM resource_declarations d LEFT JOIN blob_identities b ON b.blob_id=d.expected_blob '
                'WHERE d.owner_seq=? AND d.slot=?', (seq, slot)).fetchone()
            require(stored and (*stored[:4], stored[4].hex() if stored[4] is not None else None,
                                stored[5]) == entry, 'resource declaration mismatch')
            keys = {k.hex() for k, in self.db.execute(
                'SELECT DISTINCT b.digest FROM resource_bindings e JOIN blob_identities b USING(blob_id) '
                'WHERE e.owner_uid=? AND e.slot=? LIMIT 2', (uid, slot))}
            if h is not None:
                keys.add(h)
            if len(keys) > 1:
                self.gap(uid, slot, 'binding_conflict')
            elif not keys:
                self.gap(uid, slot, 'unknown_content')
            else:
                h = next(iter(keys))
            if h is not None:
                size = self.size_of(h)
                if size is None:
                    self.missing_object(h)
                elif n is not None and size != n:
                    self.gap(uid, slot, 'length_conflict')
        if binding:
            self.bindings += 1
            owner, slot, h = binding
            stored = self.db.execute(
                'SELECT e.owner_uid,e.slot,b.digest FROM resource_bindings e '
                'JOIN blob_identities b USING(blob_id) WHERE evidence_seq=?', (seq,)).fetchone()
            require(stored == (owner, slot, bytes.fromhex(h)), 'binding evidence mismatch')
            if not self.db.execute('SELECT 1 FROM resource_declarations d JOIN facts f '
                                   'ON f.seq=d.owner_seq WHERE f.uid=? AND d.slot=?',
                                   (owner, slot)).fetchone():
                self.gap(owner, slot, 'unresolved_target')
            if self.size_of(h) is None:
                self.missing_object(h)

    def check_counts(self, expected_positions):
        counts = self.db.execute('SELECT (SELECT count(*) FROM resource_declarations), '
                                 '(SELECT count(*) FROM resource_bindings)').fetchone()
        require(counts == (self.positions, self.bindings) and self.positions == expected_positions,
                'resource inventory mismatch')

    def check(self, inv):
        self.check_counts(inv['resource_positions'])
        gaps = [dict(owner=owner, slot=slot or None, reason=reason)
                for owner, slot, reason in sorted(self.gaps)]
        require(gaps == inv['resource_gaps'] and sorted(self.missing) == inv['missing'],
                'resource inventory mismatch')


def verify_facts(db, account, coverage_revision, resources):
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
            and row.get('account') == account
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
        bound = db.execute(
            'SELECT namespace, source_schema FROM source_bindings '
            'WHERE producer=? AND generation=?',
            (producer, generation),
        ).fetchone()
        require(bound == (ns, sc), 'source binding mismatch')
        if stream == 'coverage':
            latest_coverage = seq
        resources.observe(seq, row)
    require(latest_coverage == coverage_revision, 'coverage fact mismatch')


def verify_closed_facts(db, account, coverage_revision, resource_positions):
    resources = ResourceCheck(db, lambda h: lookup_published_size(db, h), fail_fast=True)
    verify_facts(db, account, coverage_revision, resources)
    resources.check_counts(resource_positions)


def emit_facts(db):
    for (raw,) in db.execute('SELECT raw FROM facts ORDER BY seq'):
        sys.stdout.buffer.write(raw + b'\n')


def verify_bundle(root, require_complete=False):
    require(root.is_dir() and not root.is_symlink(), 'expected a bundle directory')
    manifest_path = root / 'manifest.json'
    require(manifest_path.is_file() and not manifest_path.is_symlink(), 'missing manifest')
    manifest = json.loads(manifest_path.read_text(encoding='utf-8'))
    inv = validate_manifest(manifest)

    facts = root / 'facts.sqlite'
    verify(facts, manifest['database'])
    db = open_snapshot(facts)
    try:
        verify_snapshot_header(
            db, inv['archive'], inv['account'], manifest['source_incarnation'],
            inv['cut'], inv['object_revision'], inv['coverage_revision'],
        )
        rows = db.execute('SELECT digest,bytes,revision FROM blob_identities '
                          'JOIN blob_publications USING(blob_id) ORDER BY digest')
        require(len(inv['objects']) == inv['object_revision'], 'wrong object count')
        for item in inv['objects']:
            stored = rows.fetchone()
            require(stored and stored[:2] == (bytes.fromhex(item['hash']), item['bytes'])
                    and 1 <= stored[2] <= inv['object_revision'], 'object inventory mismatch')
        require(rows.fetchone() is None, 'extra object publication')

        objects_dir = root / 'objects'
        if objects_dir.exists() or objects_dir.is_symlink():
            require(objects_dir.is_dir() and not objects_dir.is_symlink(),
                    'unexpected objects directory')
        for item in inv['objects']:
            digest = item['hash']
            shard = objects_dir / digest[:2]
            require(shard.is_dir() and not shard.is_symlink(), 'unexpected object shard')
            verify(shard / digest, item)

        resources = ResourceCheck(db, {item['hash']: item['bytes'] for item in inv['objects']})
        verify_facts(db, inv['account'], inv['coverage_revision'], resources)
        resources.check(inv)
    finally:
        db.close()

    if require_complete:
        require(manifest['complete'], 'incomplete snapshot is not a complete backup cut')
    return manifest


def export(root, require_complete=False):
    manifest = verify_bundle(root, require_complete=require_complete)
    inv = manifest['inventory']
    db = open_snapshot(root / 'facts.sqlite')
    try:
        emit_facts(db)
        if not manifest['complete']:
            print(
                f"Warning: incomplete snapshot (not a complete backup cut): "
                f"{len(inv['missing'])} missing object(s), {len(inv['resource_gaps'])} other resource gap(s) at cut {inv['cut']}",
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
