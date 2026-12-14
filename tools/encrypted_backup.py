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
import tarfile
import tempfile


OBJECT = re.compile(r'objects/([a-f0-9]{2})/([a-f0-9]{64})')


def run(binary, root, *args):
    result = subprocess.run([binary, '--root', root, *args], check=True, stdout=subprocess.PIPE)
    return json.loads(result.stdout)


def backup(args, work):
    bundle = work / 'bundle'
    inventory = run(args.binary, args.root, 'backup', bundle)
    if inventory['missing']:
        raise ValueError('Unresolved object declarations: encrypted copy not published')
    members = ['manifest.json', 'facts.sqlite']
    for obj in inventory['objects']:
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
    return {'encrypted_cut': inventory['cut'], 'objects': len(inventory['objects'])}


def unpack(args, work):
    bundle = work / 'bundle'
    bundle.mkdir(mode=0o700)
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
    return bundle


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
            bundle = unpack(args, work)
            if args.action == 'verify':
                result = run(args.binary, work / 'check', 'restore', bundle)
            else:
                result = run(args.binary, args.root, 'restore', bundle)
        print(json.dumps(result, ensure_ascii=False))


if __name__ == '__main__':
    main()
