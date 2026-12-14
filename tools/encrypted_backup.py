"""Create/restore a local tar.age backup using age's public recipient format.

Use only trusted owner-created archives. The temporary plaintext workspace must be
on a private encrypted volume. No upload or remote repository is configured.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile

# Run with -I; import only this repository's validator, never the scratch directory.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import read_bundle


OBJECT = re.compile(r'objects/([a-f0-9]{2})/([a-f0-9]{64})')


def run(binary, root, *args):
    result = subprocess.run([binary, '--root', root, *args], check=True, stdout=subprocess.PIPE)
    return json.loads(result.stdout)


def check_cli_matches_manifest(report, manifest):
    inv = manifest['inventory']
    for key in ('archive', 'account', 'cut', 'object_revision', 'coverage_revision',
                'objects', 'missing', 'resource_gaps', 'resource_positions'):
        if report.get(key) != inv[key]:
            raise ValueError(f'CLI backup output mismatch for {key}')
    for key in ('manifest_id', 'source_incarnation', 'created_at_ms', 'complete', 'database'):
        if report.get(key) != manifest[key]:
            raise ValueError(f'CLI backup output mismatch for {key}')


def manifest_summary(manifest):
    inv = manifest['inventory']
    return {
        'manifest_id': manifest['manifest_id'],
        'archive': inv['archive'],
        'source_incarnation': manifest['source_incarnation'],
        'created_at_ms': manifest['created_at_ms'],
        'complete': manifest['complete'],
        'cut': inv['cut'],
        'object_revision': inv['object_revision'],
        'coverage_revision': inv['coverage_revision'],
        'objects': len(inv['objects']),
    }


def backup(args, work):
    bundle = work / 'bundle'
    report = run(args.binary, args.root, 'backup', bundle)
    if not report['complete']:
        raise ValueError('Unresolved object declarations: encrypted copy not published')
    manifest = read_bundle.verify_bundle(bundle, require_complete=True)
    check_cli_matches_manifest(report, manifest)
    inv = manifest['inventory']
    members = ['manifest.json', 'facts.sqlite']
    for obj in inv['objects']:
        digest = obj['hash']
        members.append(f'objects/{digest[:2]}/{digest}')
    with tempfile.NamedTemporaryFile(dir=args.file.parent) as encrypted:
        with subprocess.Popen(['age', '-r', args.recipient], stdin=subprocess.PIPE,
                              stdout=encrypted) as age:
            with age.stdin, tarfile.open(fileobj=age.stdin, mode='w|') as stream:
                for name in members:
                    stream.add(bundle / name, arcname=name, recursive=False)
            if age.wait() != 0:
                raise RuntimeError('age encryption failed')
        encrypted.flush()
        os.fsync(encrypted.fileno())
        os.link(encrypted.name, args.file)  # Never overwrite an existing backup.
        fd = os.open(args.file.parent, os.O_RDONLY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)
    summary = manifest_summary(manifest)
    summary['encrypted_cut'] = summary.pop('cut')
    return summary


def unpack(args, work):
    bundle = work / 'bundle'
    bundle.mkdir(mode=0o700)
    extracted = []
    # Authenticate the entire stream before processing any of the archive bytes.
    with tempfile.TemporaryFile(dir=work) as plain:
        subprocess.run(['age', '-d', '-i', args.identity, args.file], stdout=plain, check=True)
        plain.seek(0)
        with tarfile.open(fileobj=plain, mode='r:') as stream:
            for entry in stream:
                match = OBJECT.fullmatch(entry.name)
                if (not entry.isfile() or entry.issparse() or
                        (entry.name not in ('manifest.json', 'facts.sqlite') and
                         not (match and match[2].startswith(match[1])))):
                    raise ValueError('Unexpected backup entry')
                path = bundle / entry.name
                path.parent.mkdir(parents=True, exist_ok=True)
                with stream.extractfile(entry) as source, path.open('xb') as dest:
                    shutil.copyfileobj(source, dest, 65536)
                extracted.append(entry.name)
    manifest = read_bundle.verify_bundle(bundle, require_complete=True)
    expected = {'manifest.json', 'facts.sqlite'}
    for obj in manifest['inventory']['objects']:
        digest = obj['hash']
        expected.add(f'objects/{digest[:2]}/{digest}')
    if len(extracted) != len(expected) or set(extracted) != expected:
        raise ValueError('Encrypted archive entries do not match verified manifest')
    return bundle, manifest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, required=True)
    parser.add_argument('--work-dir', type=Path, required=True, help='Private encrypted local scratch space')
    commands = parser.add_subparsers(dest='action', required=True)
    for action in ('backup', 'verify', 'restore'):
        cmd = commands.add_parser(action)
        cmd.add_argument('file', type=Path)
        if action != 'verify':
            cmd.add_argument('--root', type=Path, required=True)
        if action == 'backup':
            cmd.add_argument('--recipient', required=True, help='Public age recipient')
        else:
            cmd.add_argument('--identity', type=Path, required=True)
    args = parser.parse_args()
    args.binary = args.binary.resolve(strict=True)
    args.file = args.file.absolute()
    if args.action == 'backup' and args.file.exists():
        parser.error('Destination already exists')
    if args.action != 'verify':
        args.root = args.root.absolute()
        if args.root.resolve() in args.work_dir.resolve().parents or args.root.resolve() == args.work_dir.resolve():
            parser.error('Use scratch space outside the archive')
        if args.root.resolve() in args.file.resolve().parents:
            parser.error('Keep the encrypted backup outside the archive')
    with tempfile.TemporaryDirectory(dir=args.work_dir) as scratch:
        work = Path(scratch)
        if args.action == 'backup':
            result = backup(args, work)
        else:
            bundle, manifest = unpack(args, work)
            if args.action == 'verify':
                result = run(args.binary, work / 'check', 'restore', bundle)
            else:
                result = run(args.binary, args.root, 'restore', bundle)
            result['manifest'] = manifest_summary(manifest)
        print(json.dumps(result, ensure_ascii=False))


if __name__ == '__main__':
    main()
