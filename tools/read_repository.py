"""Read a trusted, local strict or explicitly incomplete encrypted point without wx-db.

Output is raw JSONL on stdout, emitted only after full verification.
"""
import argparse
import contextlib
import hashlib
import io
import json
import os
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

# Run with -I; import only this repository's validator, never the scratch directory.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import read_bundle as rb

REPO_FORMAT = 'wx-protected-2'
SALVAGE_FORMAT = 'wx-salvage-1'
GAP_KEYS = {'missing_objects', 'resource_gaps', 'omitted_publications'}
SEGMENT_SIZE = 8192
MAX_ROOT_BYTES = 16 * 1024
MAX_LINE_BYTES = 1024
AGE_V1_PREFIX = b'age-encryption.org/v1\n'
ROOT_KEYS = {
    'format', 'manifest_id', 'created_at_ms', 'archive', 'account',
    'source_incarnation', 'cut', 'object_revision', 'coverage_revision',
    'resource_positions', 'segment_size', 'database', 'index',
}
REF_KEYS = {'id', 'hash', 'bytes', 'cipher'}
SEGMENT_ENTRY_KEYS = {'revision', 'hash', 'bytes', 'codec', 'stored'}


def parse_json(raw):
    def no_dups(pairs):
        obj = {}
        for k, v in pairs:
            rb.require(k not in obj, f'duplicate key: {k}')
            obj[k] = v
        return obj
    def bad_const(tok):
        raise ValueError(f'invalid JSON constant: {tok}')
    return json.loads(raw.decode('utf-8'), object_pairs_hook=no_dups, parse_constant=bad_const)


def require_hex64(value, label):
    rb.require(isinstance(value, str) and rb.HASH_RE.fullmatch(value) is not None, f'invalid {label}')


def require_ref(ref, label):
    rb.require(isinstance(ref, dict) and set(ref.keys()) == REF_KEYS, f'invalid {label}')
    require_hex64(ref['id'], f'{label} id')
    require_hex64(ref['hash'], f'{label} hash')
    rb.require(rb.is_exact_int(ref['bytes']) and ref['bytes'] >= 0, f'invalid {label} size')
    rb.require_object_spec(ref['cipher'], f'{label} cipher')
    rb.require(ref['cipher']['bytes'] <= 2 * ref['bytes'] + 16384, 'oversized ciphertext')


def validate_root(root, salvage=False):
    expected = ROOT_KEYS | {'gaps'} if salvage else ROOT_KEYS
    rb.require(isinstance(root, dict) and set(root.keys()) == expected, 'wrong point profile or structure')
    rb.require(root['format'] == (SALVAGE_FORMAT if salvage else REPO_FORMAT), 'wrong point profile')
    if salvage:
        gaps = root['gaps']
        rb.require(isinstance(gaps, dict) and set(gaps) == GAP_KEYS and
                   all(rb.is_exact_int(v) and v >= 0 for v in gaps.values()) and any(gaps.values()),
                   'invalid salvage summary')
    for k in ('manifest_id', 'archive', 'source_incarnation'):
        rb.require_uuid(root[k], k)
    rb.require(rb.is_exact_int(root['created_at_ms']) and root['created_at_ms'] > 0, 'invalid created_at_ms')
    rb.require(rb.valid_name(root['account']), 'invalid account')
    for k in ('cut', 'object_revision', 'resource_positions'):
        rb.require(rb.is_exact_int(root[k]) and root[k] >= 0, f'invalid {k}')
    rb.require(rb.is_exact_int(root['coverage_revision'])
               and 0 <= root['coverage_revision'] <= root['cut'], 'invalid coverage_revision')
    rb.require(rb.is_exact_int(root['segment_size']) and root['segment_size'] == SEGMENT_SIZE,
               'invalid segment_size')
    require_ref(root['database'], 'database')
    require_ref(root['index'], 'index')
    return root


def require_mode(path, check, label):
    try:
        st = os.lstat(path)
    except OSError as err:
        raise ValueError(label) from err
    rb.require(check(st.st_mode), label)


def data_path(repo, obj_id):
    require_hex64(obj_id, 'object id')
    cur = repo / 'data'
    for part in (None, obj_id[:2], obj_id[2:4]):
        cur = cur if part is None else cur / part
        require_mode(cur, stat.S_ISDIR, 'invalid data directory')
    return cur / f'{obj_id}.age'


def open_verified_encrypted(path, expected_hash, expected_bytes=None):
    require_mode(path, stat.S_ISREG, f'missing encrypted file: {path.name}')
    try:
        fd = os.open(path, os.O_RDONLY | getattr(os, 'O_NOFOLLOW', 0))
    except OSError as err:
        raise ValueError(f'unreadable encrypted file: {path.name}') from err
    f = os.fdopen(fd, 'rb')
    try:
        st = os.fstat(f.fileno())
        rb.require(stat.S_ISREG(st.st_mode), f'not a regular file: {path.name}')
        if expected_bytes is None:
            rb.require(st.st_size <= 2 * MAX_ROOT_BYTES, 'oversized encrypted root')
        else:
            rb.require(st.st_size == expected_bytes, 'encrypted size mismatch')
        digest, prefix, total = hashlib.sha256(), b'', 0
        for chunk in iter(lambda: f.read(65536), b''):
            if len(prefix) < len(AGE_V1_PREFIX):
                prefix += chunk[:len(AGE_V1_PREFIX) - len(prefix)]
            digest.update(chunk)
            total += len(chunk)
        rb.require(prefix.startswith(AGE_V1_PREFIX), 'expected binary age v1 file')
        rb.require(expected_bytes is None or total == expected_bytes, 'encrypted size mismatch')
        rb.require(digest.hexdigest() == expected_hash, 'encrypted content mismatch')
        f.seek(0)
        return f
    except BaseException:
        f.close()
        raise


def stream_command(cmd, stdin_file, max_bytes, label, dest=None, exact_bytes=None, expected_hash=None):
    proc = subprocess.Popen(cmd, stdin=stdin_file, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    digest, total = hashlib.sha256(), 0
    try:
        while True:
            chunk = proc.stdout.read(min(65536, max_bytes + 1 - total))
            if not chunk:
                break
            total += len(chunk)
            rb.require(total <= max_bytes, f'{label} exceeds size limit')
            digest.update(chunk)
            if dest is not None:
                dest.write(chunk)
        proc.stdout.close()
        rc = proc.wait()
    except BaseException:
        if proc.stdout and not proc.stdout.closed:
            proc.stdout.close()
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        raise
    rb.require(rc == 0, f'{label} failed')
    rb.require(exact_bytes is None or total == exact_bytes, f'{label} size mismatch')
    rb.require(expected_hash is None or digest.hexdigest() == expected_hash, f'{label} content mismatch')


def decrypt_ref(repo, identity, ref, label, dest_path=None):
    path = data_path(repo, ref['id'])
    with open_verified_encrypted(path, ref['cipher']['hash'], ref['cipher']['bytes']) as enc:
        with (dest_path.open('wb') if dest_path else contextlib.nullcontext()) as out:
            stream_command(['age', '-d', '-i', str(identity)], enc, ref['bytes'], label,
                           dest=out, exact_bytes=ref['bytes'], expected_hash=ref['hash'])


def iter_jsonl_lines(path, expected_lines):
    count = 0
    with path.open('rb') as f:
        for line in iter(lambda: f.readline(MAX_LINE_BYTES + 1), b''):
            count += 1
            rb.require(count <= expected_lines, 'too many JSONL lines')
            rb.require(len(line) <= MAX_LINE_BYTES and line.endswith(b'\n') and b'\r' not in line,
                       'invalid JSONL line framing')
            yield parse_json(line[:-1])
    rb.require(count == expected_lines, 'wrong JSONL line count')


def verify_stored_object(repo, identity, scratch, entry):
    stored = entry['stored']
    if entry['codec'] == 'raw':
        rb.require(stored['hash'] == entry['hash'] and stored['bytes'] == entry['bytes'],
                   'raw object metadata mismatch')
        decrypt_ref(repo, identity, stored, 'object decryption')
        return
    rb.require(stored['bytes'] < entry['bytes'], 'invalid compressed size')
    obj_tmp = scratch / 'object.tmp'
    try:
        decrypt_ref(repo, identity, stored, 'object decryption', dest_path=obj_tmp)
        with obj_tmp.open('rb') as encoded:
            stream_command(['zstd', '-q', '-d', '-M32MB', '--stdout'], encoded, entry['bytes'],
                           'zstd decompression', exact_bytes=entry['bytes'], expected_hash=entry['hash'])
    finally:
        if obj_tmp.exists():
            obj_tmp.unlink()


def verify_publications(repo, identity, scratch, root, db):
    obj_rev, seg_size = root['object_revision'], root['segment_size']
    expected_segments = (obj_rev + seg_size - 1) // seg_size
    index_ref = root['index']
    rb.require(index_ref['bytes'] <= expected_segments * MAX_LINE_BYTES, 'index exceeds size bound')
    rb.require(obj_rev == 0 or index_ref['bytes'] > 0, 'empty index for non-empty repository')
    pub_rows = db.execute(
        'SELECT p.revision, b.digest, p.bytes, q.reason '
        'FROM blob_publications p JOIN blob_identities b USING(blob_id) '
        'LEFT JOIN quarantined_objects q USING(blob_id) ORDER BY p.revision'
    )
    index_path, seg_path, expected_rev = scratch / 'index.jsonl', scratch / 'segment.jsonl', 1
    try:
        decrypt_ref(repo, identity, index_ref, 'index decryption', dest_path=index_path)
        for seg_idx, seg_ref in enumerate(iter_jsonl_lines(index_path, expected_segments)):
            require_ref(seg_ref, 'segment ref')
            expected_rows = min(seg_size, obj_rev - seg_idx * seg_size)
            rb.require(0 < seg_ref['bytes'] <= expected_rows * MAX_LINE_BYTES, 'segment exceeds size bound')
            try:
                decrypt_ref(repo, identity, seg_ref, 'segment decryption', dest_path=seg_path)
                for entry in iter_jsonl_lines(seg_path, expected_rows):
                    rb.require(isinstance(entry, dict), 'invalid segment entry')
                    rb.require(rb.is_exact_int(entry['revision']) and entry['revision'] == expected_rev,
                               'invalid object revision')
                    require_hex64(entry['hash'], 'object hash')
                    rb.require(rb.is_exact_int(entry['bytes']) and entry['bytes'] >= 0, 'invalid object size')
                    row = pub_rows.fetchone()
                    rb.require(row and row[:3] == (expected_rev, bytes.fromhex(entry['hash']), entry['bytes']),
                               'object publication mismatch')
                    if row[3] is not None:
                        rb.require(root['format'] == SALVAGE_FORMAT and
                                   set(entry) == {'revision', 'hash', 'bytes', 'omitted'} and
                                   entry['omitted'] == row[3], 'invalid publication omission')
                    else:
                        rb.require(set(entry) == SEGMENT_ENTRY_KEYS, 'invalid member structure')
                        rb.require(entry['codec'] in ('raw', 'zstd'), 'invalid object codec')
                        require_ref(entry['stored'], 'stored object')
                        verify_stored_object(repo, identity, scratch, entry)
                    expected_rev += 1
            finally:
                if seg_path.exists():
                    seg_path.unlink()
    finally:
        if index_path.exists():
            index_path.unlink()
    rb.require(expected_rev - 1 == obj_rev and pub_rows.fetchone() is None, 'publication count mismatch')


class SalvageCheck(rb.ResourceCheck):
    """Count discrepancies per observation, not once per recurring slot."""
    def __init__(self, db):
        super().__init__(db, lambda h: rb.lookup_published_size(db, h))
        self.discrepancies = 0

    def gap(self, owner, slot, reason):
        self.discrepancies += 1

    def missing_object(self, digest):
        # Count distinct undeployed identities in the validated dictionary instead.
        pass

    def verify(self, root):
        rb.verify_facts(self.db, root['account'], root['coverage_revision'], self)
        self.check_counts(root['resource_positions'])
        missing, omitted = self.db.execute(
            'SELECT (SELECT count(*) FROM blob_identities b WHERE NOT EXISTS '
            '(SELECT 1 FROM blob_publications p WHERE p.blob_id=b.blob_id)), '
            '(SELECT count(*) FROM quarantined_objects)').fetchone()
        counts = dict(resource_gaps=self.discrepancies, missing_objects=missing, omitted_publications=omitted)
        rb.require(counts == root['gaps'], 'salvage exception totals differ from snapshot')


def read_repository(repo_arg, point, identity_arg, work_arg, *, salvage=False):
    require_hex64(point, 'point')
    require_mode(repo_arg, stat.S_ISDIR, 'invalid repository directory')
    require_mode(identity_arg, stat.S_ISREG, 'invalid identity file')
    require_mode(work_arg, stat.S_ISDIR, 'invalid work directory')
    repo, identity, work_dir = (p.resolve(strict=True) for p in (repo_arg, identity_arg, work_arg))
    rb.require(repo not in identity.parents, 'identity must be outside repository')
    rb.require(work_dir != repo and repo not in work_dir.parents, 'work directory must be outside repository')

    roots_dir = repo / 'roots'
    require_mode(roots_dir, stat.S_ISDIR, 'invalid roots directory')
    with open_verified_encrypted(roots_dir / f'{point}.age', point) as enc_root:
        buf = io.BytesIO()
        stream_command(['age', '-d', '-i', str(identity)], enc_root, MAX_ROOT_BYTES,
                       'root decryption', dest=buf)
    root = validate_root(parse_json(buf.getvalue()), salvage)

    with tempfile.TemporaryDirectory(dir=work_dir) as tmp:
        scratch = Path(tmp)
        facts_path = scratch / 'facts.sqlite'
        decrypt_ref(repo, identity, root['database'], 'database decryption', dest_path=facts_path)
        db = rb.open_snapshot(facts_path)
        try:
            rb.verify_snapshot_header(
                db, root['archive'], root['account'], root['source_incarnation'],
                root['cut'], root['object_revision'], root['coverage_revision'], salvage=salvage,
            )
            verify_publications(repo, identity, scratch, root, db)
            if salvage:
                SalvageCheck(db).verify(root)
                print('INCOMPLETE salvage point:', json.dumps(root['gaps'], sort_keys=True), file=sys.stderr)
            else:
                rb.verify_closed_facts(db, root['account'], root['coverage_revision'], root['resource_positions'])
            rb.emit_facts(db)
            sys.stdout.buffer.flush()
        finally:
            db.close()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('repo', type=Path)
    parser.add_argument('point')
    parser.add_argument('--identity', type=Path, required=True)
    parser.add_argument('--work-dir', type=Path, required=True)
    parser.add_argument('--salvage', action='store_true', help='Require an incomplete salvage point')
    args = parser.parse_args()
    read_repository(args.repo, args.point, args.identity, args.work_dir, salvage=args.salvage)
