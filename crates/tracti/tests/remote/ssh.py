#!/usr/bin/python3
"""Single synthetic SSH channel. No network, no shell, no real SSH."""
import json
import os
from pathlib import Path
import subprocess
import sys
import time

root = Path(__file__).parent
key = root / 'server/state/orchestrator/jobs_ed25519'
dest = sys.argv[-2]
options = ('-F /dev/null -T -a -x -o BatchMode=yes -o ClearAllForwardings=yes '
           '-o ForwardAgent=no -o ForwardX11=no -o ConnectTimeout=5 '
           '-o ServerAliveInterval=5 -o ServerAliveCountMax=2 -o IdentitiesOnly=yes '
           '-o IdentityAgent=none -o PreferredAuthentications=publickey '
           '-o StrictHostKeyChecking=yes -o UpdateHostKeys=no -i').split()
probe = sys.argv[2]=='PermitLocalCommand=yes'
if (os.environ.get('LC_ALL') != 'C' or os.environ.get('SHELL') != '/bin/sh'
        or 'BASH_ENV' in os.environ or 'ENV' in os.environ):
    (root / 'bad-ssh-environment').touch()
if probe:
    options = ['-o','PermitLocalCommand=yes','-o','LocalCommand=echo tracti-probe-authenticated'] + options
assert dest in ('user@one', 'user@two')
assert sys.argv[1:] == options + [str(key), '--', dest, 'tracti jobs agent --forced']
assert key.stat().st_mode & 0o777 == 0o600
host = root / dest.split('@')[1]
if (host / "noisy").exists():
    print("do-not-echo" * 7000, file=sys.stderr)
if (host / 'diagnostic').exists():
    mode = (host / 'diagnostic').read_text()
    print('do-not-echo-ssh-diagnostic', file=sys.stderr)
    if mode == 'garbage':
        print('do-not-echo-remote-output')
        sys.exit(0)
    if mode == 'missing':
        print('tracti: not found', file=sys.stderr)
        sys.exit(127)
    print(mode, file=sys.stderr)
    sys.exit(255)
if (host / 'bad-key').exists():
    print('@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @', file=sys.stderr)
    print(f'Host key for {host.name} has changed and you have requested strict checking.', file=sys.stderr)
    print('Host key verification failed.', file=sys.stderr)
    sys.exit(255)
if (host / 'refuse').exists():
    sys.exit(255)

if probe:
    for flag,message in [('permission','Permission denied (publickey).'),
                         ('invalid-key','Load key: invalid format'),
                         ('other-exit','unknown')]:
        if (host/flag).exists():
            print(message,file=sys.stderr)
            sys.exit(255 if flag!='other-exit' else 1)
    if not (host/'silent').exists():
        print('tracti-probe-authenticated',flush=True)
    if (host/'malformed').exists():
        print('partial',flush=True)
        sys.exit(255)
    if (host/'timeout').exists() or (host/'silent').exists():
        assert json.loads(sys.stdin.buffer.readline())['command']=='hello'
        (root/'deadline').touch()
        time.sleep(600)

poison = str(root / 'untrusted')
env = dict.fromkeys(['HOME', 'PATH', 'TRACTI_DOCKER', 'TRACTI_JOBS_CONFIG', 'TRACTI_CONFIG',
                     'TRACTI_JOBS_STATE', 'TRACTI_GIT', 'TRACTI_DB', 'XDG_DATA_HOME',
                     'XDG_CONFIG_HOME', 'XDG_STATE_HOME', 'TRACTI_TEST_JOBS_EXPIRY'], poison)
env['SSH_ORIGINAL_COMMAND'] = 'touch ' + poison
args = [(root / 'exe').read_text(), 'jobs', 'agent', '--forced',
        '--state', host / 'state', '--config', host / 'jobs.toml']
with subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=env) as agent:
    for line in sys.stdin.buffer:
        req = json.loads(line)
        cmd = req['command']
        name = cmd if isinstance(cmd, str) else next(iter(cmd))
        offset = None if isinstance(cmd, str) else cmd[name].get('offset')
        with (host / 'requests').open('a') as f:
            print(os.getpid(), name, offset, file=f)
        if (host / 'skew').exists():
            print(json.dumps(dict(request_id=req['request_id'], protocol=42, reply='future')), flush=True)
            break
        if name == 'inspect' and (host / 'hold').exists():
            (host / 'held').touch()
            while (host / 'hold').exists():
                time.sleep(.02)
            if (host / 'refuse').exists():
                # Also break an already-open scheduler connection.
                break
        stall = host / ('stall-' + name)
        if stall.exists():
            (host / ('waiting-' + name + '-' + str(os.getpid()))).touch()
            while stall.exists():
                time.sleep(.02)
        agent.stdin.write(line)
        agent.stdin.flush()
        result = agent.stdout.readline()
        assert result
        if name in ('stop', 'collect', 'fence'):
            # Count completed agent calls, including an idempotent replay.
            reply = json.loads(result)['reply']
            outcome = reply if isinstance(reply, str) else next(iter(reply))
            with (host / 'completed').open('a') as f:
                print(name, cmd[name]['attempt']['job'], outcome, file=f)
            stall = host / ('stall-reply-' + name)
            if stall.exists():
                (host / ('waiting-reply-' + name + '-' + str(os.getpid()))).touch()
                while stall.exists():
                    time.sleep(.02)
        if name == 'inspect' and (host / 'old').exists():
            (host / 'old').rename(host / 'captured')
            while (host / 'captured').exists():
                time.sleep(.02)
        if name == 'launch' and (host / 'failure').exists():
            fault = (host / 'failure').read_text()
            (host / 'hold').touch()
            if fault == 'garbage':
                print('not JSON', flush=True)
            elif fault == 'hang':
                (host / 'hung').touch()
                while (host / 'hung').exists():
                    time.sleep(.02)
            break
        marker = host / ('drop-' + name)
        if offset == 65536 and marker.exists():
            marker.unlink()
            if name == 'logs':
                # A complete but mismatched reply cannot advance the cursor.
                data = json.loads(result)
                data['request_id'] += 1
                print(json.dumps(data), flush=True)
            break
        if name == 'logs' and (host / 'check-secret-logs').exists():
            data = json.loads(result)
            chunk = data['reply']['logs']
            assert 'total' not in chunk
            (host / 'checked-secret-logs').touch()
            # Simulate an older worker for the second, HTTP-side guard.
            chunk['total'] = 7
            result = json.dumps(data).encode() + b'\n'
        if name == 'read_output' and (host / 'corrupt').exists():
            r = json.loads(result)
            data = r['reply']['output_chunk']
            data['bytes'] = 'AAAA' + data['bytes'][4:]
            result = json.dumps(r).encode() + b'\n'
        sys.stdout.buffer.write(result)
        sys.stdout.buffer.flush()
