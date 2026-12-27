#!/usr/bin/python3
"""Synthetic local engine. No subprocesses or real Docker access."""
import fcntl
import time
import json
import os
import sys
from pathlib import Path

root = Path(__file__).parent
args = sys.argv[1:]
assert args[0] == '--host=unix:///var/run/docker.sock'
assert args[1].startswith('--config=')
with (root / 'calls').open('a') as f:
    print(json.dumps(args), file=f)
op, args = args[2], args[3:]
fault = root / 'fault'
mode = fault.read_text() if fault.exists() else ''
zero = '0001-01-01T00:00:00Z'
now = '2026-12-20T00:00:00Z'


def options(key):
    prefix = '--' + key + '='
    return [a[len(prefix):] for a in args if a.startswith(prefix)]


def emit(value):
    print(json.dumps(value))


def stall_reply():
    (root / 'expire').touch()
    time.sleep(30)


if (root / 'observe-lock').exists():
    with (root / 'state/launch.lock').open('r') as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            held = False
        except BlockingIOError:
            held = True
        with (root / 'locks').open('a') as f:
            print(op, held, os.readlink('/proc/self/fd/0'), file=f)
if op == 'rm' and (root / 'rm').exists():
    with (root / 'rm').open() as gate:
        (root / 'rm.ready').touch()
        fcntl.flock(gate, fcntl.LOCK_EX)
if mode == 'pause-' + op or (op == 'rm' and mode == 'pause-lost-remove'):
    (root / 'waiting').touch()
    for _ in range(2400 if op == 'create' else 300):
        if (root / 'resume').exists():
            break
        time.sleep(0.01)

if op == 'info' and mode == 'info-error':
    sys.exit(1)
if op == 'ps' and mode == 'journal-churn':
    # Publish five fences for job 1 during each of the first five listings.
    # The listing cannot finish before the writes, even on a busy machine.
    marker = root / 'changes'
    n = int(marker.read_text()) if marker.exists() else 0
    if n < 5:
        with (root / 'state/launch.lock').open() as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            path = root / 'state/journal.json'
            journal = json.loads(path.read_text())
            for attempt in range(2 + 5*n, 7 + 5*n):
                journal['attempts'][f'tracti-1-a{attempt}'] = 'Fenced'
                tmp = path.with_suffix('.tmp')
                tmp.write_text(json.dumps(journal))
                tmp.replace(path)
        marker.write_text(str(n + 1))
if op == 'ps' and mode == 'churn':
    marker = root / 'changes'
    n = int(marker.read_text()) if marker.exists() else 0
    if n < 12:
        marker.write_text(str(n + 1))
        config = root / 'jobs.toml'
        config.write_text(config.read_text().split('reserve=')[0] + f'reserve={n+1}\n')
if op == 'info':
    emit(dict(OSType='linux', NCPU=8, MemoryLimit=True, SwapLimit=True,
              CpuCfsQuota=True, CPUShares=True, PidsLimit=True, Runtimes={'runc': {}}))
elif op == 'ps':
    filters = options('filter')
    if mode.startswith('omit-') and len(filters) == 4:
        sys.exit(0)
    if mode == 'stall-inventory' and len(filters) == 2:
        (root / 'stall').write_text(str(os.getpid()))
        while not (root / 'resume').exists():
            time.sleep(0.05)
    if mode == 'mutate-after-manifest' and len(filters) == 4:
        marker = root / 'manifest-observed'
        if marker.exists():
            with (root / 'state/outputs/1/sub/out').open('r+b') as output:
                output.write(b'*')
        marker.touch()
    assert len(filters) in (2, 4) and '--all' in args and '--no-trunc' in args
    for path in sorted(root.glob('*.container')):
        cid, name, labels, _, _ = json.loads(path.read_text())
        if all(f'label={k}={labels.get(k)}' in filters for k in ('tracti.worker', 'tracti.controller')):
            if len(filters) == 4 and not all(f'label={k}={labels.get(k)}' in filters for k in ('tracti.job', 'tracti.attempt')):
                continue
            emit([cid, labels['tracti.worker'], labels['tracti.controller']])
        elif mode == 'bad-filter':
            emit([cid, labels.get('tracti.worker', ''), labels.get('tracti.controller', '')])
elif op == 'events':
    assert 'type=container' in options('filter')
    cid, = [v.split('=',1)[1] for v in options('filter') if v.startswith('container=')]
    assert len(cid)==64
    if 'event=oom' not in options('filter'):
        assert '.TimeNano' in args[-1] and 'exitCode' in args[-1]
        assert not (root / (cid + '.container')).exists()
        if mode == 'no-events':
            sys.exit(1)
        end = time.time_ns() // 1000000 * 1000000
        if mode == 'die-only':
            print('oom', cid, end - 2000000000)
            print('die', cid, end - 1000000000, 137)
            sys.exit(0)
        if mode != 'expired-events':
            print('create', cid, end - 3000000000)
        if (root / 'pending-start').exists():
            print('start', cid, end - 2000000000)
            print('die', cid, end - 1000000000, 9)
        print('destroy', cid, end)
        sys.exit(0)
    if mode == 'slow-oom':
        time.sleep(6)
    if (root / 'oom').exists():
        mode = (root / 'oom').read_text()
        if mode == 'event':
            print('oom ' + cid)
        if mode == 'unrelated':
            print('oom ' + 'f'*64)
elif op == 'create':
    command = args[args.index('--')+1:]
    args = args[:args.index('--')]
    labels = dict(x.split('=', 1) for x in options('label'))
    name, = options('name')
    cid = '%056x%08x' % (int(labels['tracti.job']), int(labels['tracti.attempt']))
    if 'HF_TOKEN' in args:
        assert os.environ['HF_TOKEN'] == 'private-test-value'
        (root / 'received').touch()
        print(os.environ['HF_TOKEN'], file=sys.stderr)
    if mode == 'create-error':
        sys.exit(1)
    mounts = []
    for m in options('mount'):
        fields = dict(x.split('=', 1) for x in m.split(',') if '=' in x)
        mounts.append(dict(Type='bind', Source=fields['src'], Destination=fields['dst'],
                           RW='readonly' not in m.split(',')))
    state = dict(Status='created', Pid=0, StartedAt=zero, FinishedAt=zero, ExitCode=0, OOMKilled=False)
    if mode == 'defer-create':
        (root / 'pending').write_text(json.dumps([cid, '/' + name, labels, state, mounts]))
        sys.exit(1)
    with (root / (cid + '.container')).open('x') as f:
        json.dump([cid, '/' + name, labels, state, mounts], f)
    if mode == 'hang-create':
        stall_reply()
    if mode != 'lost-create':
        print(cid)
elif op == 'container':
    assert args[:2] == ['inspect', '--format']
    for cid in args[3:]:
        if cid.startswith('tracti-'):
            path = next((p for p in root.glob('*.container')
                         if json.loads(p.read_text())[1] == '/' + cid), None)
        else:
            assert len(cid) == 64 and int(cid, 16) >= 0
            path = root / (cid + '.container')
        if mode == 'omit-error':
            print('synthetic daemon error', file=sys.stderr)
            sys.exit(1)
        if path is None or not path.exists():
            print('Error response from daemon: No such container: ' + cid, file=sys.stderr)
            sys.exit(1)
        data = json.loads(path.read_text())
        state = data[3]
        if mode == 'lose-start-inspection' and state['Status'] == 'running':
            sys.exit(1)
        if '{{.State.OOMKilled}}' in args:
            print('true' if (root / 'oom').exists() and (root / 'oom').read_text()=='late' else 'false')
            sys.exit(0)
        if mode == 'vanish-inspect' and not (root / 'vanished').exists():
            (root / 'vanished').touch()
            path.unlink()
            sys.exit(1)
        if mode == 'hang-verify' and state['Status'] == 'created':
            stall_reply()
        if mode == 'omit-id':
            data[0] = 'e' * 64
        if mode in ('bad-inspect', 'omit-label'):
            data[2]['tracti.worker'] = 'wrong'
        emit(data)
else:
    cid = args[-1]
    assert len(cid) == 64 and int(cid, 16) >= 0
    path = root / (cid + '.container')
    data = json.loads(path.read_text())
    state = data[3]
    if op == 'logs':
        logs = root / (cid + '.log')
        if logs.exists():
            sys.stdout.buffer.write(logs.read_bytes())
        if mode == 'exit-after-two-logs' and state['Status'] == 'running':
            first = root / 'first-log'
            if first.exists():
                state.update(Status='exited', FinishedAt=now, ExitCode=0)
                tmp = path.with_suffix('.tmp')
                tmp.write_text(json.dumps(data))
                tmp.replace(path)
            else:
                first.touch()
        if mode == 'logs-error':
            sys.exit(1)
    elif op == 'rm':
        if (root / 'pending-start').exists():
            # The daemon handles the in-flight start and the job exits
            # after the worker observed created but before it handles rm.
            (root / 'starts').write_text(cid + '\n')
            state.update(Status='exited', StartedAt=now, FinishedAt='2026-12-20T00:00:01Z', ExitCode=9)
            path.write_text(json.dumps(data))
        assert state['Status'] != 'running'
        path.unlink()
        if mode not in ('lost-remove', 'pause-lost-remove'):
            print(cid)
    else:
        assert op in ('start', 'stop')
        if op == 'start':
            assert state['Status'] == 'created'
            if mode == 'defer-start':
                (root / 'pending-start').touch()
                sys.exit(1)
            if mode == 'start-error':
                sys.exit(1)
            state.update(Status='running', StartedAt=now)
            with (root / 'starts').open('a') as f:
                print(cid, file=f)
            if mode.startswith('exit:'):
                state.update(Status='exited', FinishedAt=now, ExitCode=int(mode[5:]))
        else:
            state.update(Status='exited', FinishedAt=now, ExitCode=143)
        path.write_text(json.dumps(data))
        if mode == 'hang-start' and op == 'start':
            stall_reply()
        if mode == 'stop-error' and op == 'stop':
            sys.exit(1)
        if mode != 'lost-' + op:
            print(cid)
