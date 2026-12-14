"""Exercise one continuous archive owner. Duration alone is not release qualification."""
import argparse
import json
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from verify_owner import (call_json, check, http_get_json, make_producer_helpers,
                          owner_status, run_owner, wait_for)


def resources(pid):
    proc = Path('/proc') / str(pid)
    if sys.platform.startswith('linux'):
        status = (proc / 'status').read_text().splitlines()
        rss_kib = int(next(line for line in status if line.startswith('VmRSS:')).split()[1])
        descriptors = len(list((proc / 'fd').iterdir()))
    else:
        rss_kib = int(subprocess.check_output(['ps', '-p', str(pid), '-o', 'rss='], timeout=5))
        descriptors = None
    return rss_kib, descriptors


def run(binary, work, seconds, interval, report_every):
    root = work / 'a'
    archive = [binary, '--root', root]
    identity = call_json(*archive, 'init', '--account', 'test')[0]
    producer, observe, pins = make_producer_helpers(binary, work / 'q', work / 'input')
    send = [*producer, 'push', *pins(identity), '--once', '--', *archive, 'receive-stream', '--live']
    count = 0
    worst = 0.0
    peaks = {}
    with run_owner(binary, root, '--web-port', '0', stop_signal=signal.SIGTERM) as (owner, _, _):
        port = wait_for(lambda: owner_status(archive, owner.pid)['web']['port'], 'browser unavailable')
        start = time.monotonic()
        while True:
            count += 1
            begin = time.monotonic()
            observe('message', f'm{count}', room=f'r{count % 16}', sender='test',
                    time=count, order=count, text=f'ownerprobe {count}')
            receipt = call_json(*send)[0]
            check(receipt['facts'] == 1 and not receipt['rejected_facts'], receipt)
            wait_for(lambda: http_get_json(port, 'search?text=ownerprobe')['total'] == count,
                     'unsearchable committed observation')
            state = owner_status(archive, owner.pid)
            check(state['head'] == count and not state['transient_errors'], state)
            check(owner.poll() is None, 'owner exited')
            worst = max(worst, time.monotonic() - begin)
            elapsed = time.monotonic() - start
            if count == 1 or count % report_every == 0 or elapsed >= seconds:
                rss, fds = resources(owner.pid)
                sample = dict(rss_kib=rss, descriptors=fds, wal_bytes=state['space']['wal_bytes'])
                for key, value in sample.items():
                    if value is not None:
                        peaks[key] = max(value, peaks.get(key, 0))
                print(json.dumps(dict(owner_pid=owner.pid, batches=count, elapsed_s=elapsed,
                                      worst_visible_s=worst, current=sample, peaks=peaks,
                                      reached_72h=elapsed >= 259200)), flush=True)
            if elapsed >= seconds:
                break
            time.sleep(max(0, min(start + seconds, begin + interval) - time.monotonic()))
    check(call_json(*archive, 'status')[0]['head'] == count, 'durable cut changed after stop')
    check(call_json(*producer, 'status')[0]['pending_items'] == 0, 'unacknowledged facts')
    check(call_json(*archive, 'search', 'ownerprobe')[0]['total'] == count, 'reopen mismatch')
    print('PASS: continuous PID, exact receipts, HTTP visibility and durable reopen')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--seconds', type=int, default=12)
    parser.add_argument('--interval', type=int, default=2)
    parser.add_argument('--report-every', type=int, default=30)
    args = parser.parse_args()
    if min(args.seconds, args.interval, args.report_every) < 1:
        parser.error('duration, interval and reporting cadence must be positive')
    with tempfile.TemporaryDirectory(prefix='wx-run-') as tmp:
        run(args.binary.resolve(strict=True), Path(tmp), args.seconds, args.interval, args.report_every)
