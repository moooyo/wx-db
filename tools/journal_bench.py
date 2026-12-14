"""Measure bounded inventory ingestion and optional local receipt drain on synthetic data."""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile
import time


def bench(binary, size, batches, drain):
    with tempfile.TemporaryDirectory(prefix='journal-bench-') as tmp:
        work = Path(tmp)
        queue = work / 'journal'
        source = work / 'source.json'
        producer = [binary, '--root', queue, 'producer', '--account', 'fixture', '--producer', 'bench']
        archive = [binary, '--root', work / 'vault']

        def run(*args):
            return subprocess.run(args, check=True, capture_output=True, timeout=300).stdout

        if drain:
            identity = json.loads(run(*archive, 'init', '--account', 'fixture'))
            push = [*producer, 'push', '--destination', identity['uid'], '--incarnation',
                    identity['incarnation'], '--', *archive, 'receive-stream']
        for batch in range(batches):
            first = batch * size
            records = [dict(local_key=str(i), payload=dict(room='r', time=i, order=i,
                            sender='peer', text='meeting ' + str(i))) for i in range(first, first + size)]
            source.write_text(json.dumps(dict(source_namespace='a', schema_version='v1', generation='one',
                relation='message', range_start=str(first), range_end=str(first + size - 1),
                cursor_value=str(first + size - 1), coverage_state='complete', policy_version='one',
                detect_replacement=False, records=records)), encoding='utf-8')
            start = time.monotonic()
            result = json.loads(run(*producer, 'inventory', source))
            captured = time.monotonic()
            if result['mutated_count'] != size or not result['cursor_advanced']:
                raise RuntimeError('unexpected capture result')
            if drain:
                run(*push)
            finished = time.monotonic()
            state = json.loads(run(*producer, 'status'))
            expected = first + size
            if state['pending_items'] != (0 if drain else expected) or state['total_observations'] != expected:
                raise RuntimeError('unexpected backlog')
            print(json.dumps(dict(n=expected, capture_s=round(captured-start, 4),
                  drain_s=round(finished-captured, 4) if drain else None,
                  retained=state['retained_observations'], pending=state['pending_items'],
                  retained_payload_bytes=state['retained_payload_bytes'],
                  journal_file_bytes=sum(f.stat().st_size for f in queue.rglob('*') if f.is_file()))), flush=True)
        if json.loads(run(*producer, 'inventory', source))['unchanged_count'] != size:
            raise RuntimeError('unchanged records requeued')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--size', type=int, default=2000)
    parser.add_argument('--batches', type=int, default=5)
    parser.add_argument('--drain', action='store_true')
    args = parser.parse_args()
    if not 1 <= args.size <= 20000 or args.batches < 1:
        parser.error('use 1..20000 rows per batch and at least one batch')
    bench(args.binary.resolve(strict=True), args.size, args.batches, args.drain)
