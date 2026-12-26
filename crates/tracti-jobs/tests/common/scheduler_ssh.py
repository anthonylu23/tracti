#!/usr/bin/python3
"""One synthetic SSH destination with controllable command failures."""
import hashlib
import json
from pathlib import Path
import sys
import time

root = Path(__file__).parent


def record(name):
    with (root / name).open('a') as out:
        print(time.monotonic(), file=out)


def hold(kind, marker=None):
    if (root / (marker or f'hold-{kind}')).exists():
        record(f'held-{kind}')
        while not (root / f'release-{kind}').exists():
            time.sleep(.01)


def stopped(attempt):
    return root / f"{attempt['job']}-{attempt['number']}.stopped"


def fail(name):
    record(name)
    if (root / 'stall').exists():
        time.sleep(30)
    sys.exit(1)


record('opened')
if (root / 'down').exists():
    record('connections')
    sys.exit(255)

caps = dict(worker_id='box', enabled=True, docker=True, pool=dict(cpus=8, memory=16 << 30),
            reserve=0, allowed_images=['img'], volumes={}, gpu_devices=[])
host = dict(free_memory=16 << 30, pressured=False, devices=[])
for line in sys.stdin:
    req = json.loads(line)
    cmd = req['command']
    if cmd == 'inspect':
        record('inspections')
        if (root / 'hold-inventory').exists():
            record('inspecting')
            time.sleep(30)
        rows = []
        for path in root.glob('*.container'):
            try:
                rows.append(json.loads(path.read_text()))
            except FileNotFoundError:
                pass  # A concurrent stop removed it.
        if (root / 'pause-replies').exists():
            record('sampled')
            number = len((root / 'sampled').read_text().splitlines())
            while not (root / f'reply-{number}').exists():
                time.sleep(.01)
        reply = dict(inventory=dict(capabilities=caps, evidence=host, containers=rows))
    elif 'launch' in cmd and (root / 'deny-launch').exists():
        (root / 'deny-refresh').touch()
        reply = dict(refused='artifact_missing')
    elif 'launch' in cmd:
        launch = cmd['launch']
        attempt = launch['attempt']
        job = attempt['job']
        hold('launches', f'hold-launch-{job}')
        if stopped(attempt).exists():
            record('late-refusals')
            reply = dict(refused='inventory_conflict')
        else:
            c = dict(attempt=attempt, name=f"tracti-{job}-a{attempt['number']}",
                     digest=launch['resolved']['digest'], reservation=launch['reservation'],
                     started_at='2026-12-20T00:00:00Z')
            (root / f'{job}.container').write_text(json.dumps(c))
            reply = dict(launched=dict(container=c, evidence=host))
    elif 'fence' in cmd:
        record('fencing')
        while not (root / 'confirm-fence').exists():
            time.sleep(.01)
        fence = cmd['fence']
        reply = dict(fenced=dict(attempt=fence['attempt'], digest=fence['digest'],
                                 execution='unknown', oom_evidence='unknown'))
    elif 'stop' in cmd:
        attempt = cmd['stop']['attempt']
        job = attempt['job']
        hold('stops', f'hold-stop-{job}')
        if (root / f'refuse-{job}').exists():
            if (root / 'failed').exists():
                record('failed')
                print(json.dumps(dict(protocol=1, request_id=req['request_id'],
                                      reply=dict(refused='unreachable'))), flush=True)
                continue
            fail('failed')
        container = root / f'{job}.container'
        execution = 'started' if container.exists() else 'never_started'
        container.unlink(missing_ok=True)
        stopped(attempt).touch()
        reply = dict(stopped=dict(attempt=attempt, execution=execution, oom_evidence='unknown'))
    elif 'collect' in cmd:
        record('collects')
        hold('collects')
        reply = 'not_found' if (root / 'collect-not-found').exists() else 'collected'
    elif 'has_artifact' in cmd:
        present = (root / cmd['has_artifact']['sha256']).exists()
        if present:
            record('refreshes')
        if present and (root / 'deny-launch').exists() and not (root / 'release-stale').exists():
            # Finish the concurrent refresh with its old answer after refusal.
            while not (root / 'release-stale').exists():
                time.sleep(.01)
            reply = dict(artifact=dict(present=True))
        elif (root / 'deny-refresh').exists():
            reply = dict(refused='artifact_missing')
        else:
            reply = dict(artifact=dict(present=present))
    elif 'put_artifact' in cmd:
        hold('uploads')
        if cmd['put_artifact']['sha256'] == hashlib.sha256(b'broken').hexdigest():
            fail('uploads')
        (root / cmd['put_artifact']['sha256']).touch()
        reply = dict(artifact=dict(present=True))
    else:
        sys.exit(1)
    print(json.dumps(dict(protocol=1, request_id=req['request_id'], reply=reply)), flush=True)
