"""CLI -> ephemeral loopback HTTP -> scheduler -> fake ssh -> locked agent."""
import errno
import base64
import hashlib
import pty
import tty
import http.client
import http.server
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import threading
import time

exe, scenario, tmp = sys.argv[1:]
root = Path(tmp)
# Cargo can replace the unversioned CLI path while the server is running.
# Every SSH child must use the very same build as the first handshake.
try:
    os.link(exe, root / 'tracti')
except OSError as e:
    if e.errno != errno.EXDEV:
        raise
    shutil.copy(exe, root / 'tracti')
exe = str(root / 'tracti')
here = Path(__file__).resolve().parent
real = scenario == 'real'
controller = 'tracti-test-3a-' + root.name
server, client, one, two = [root / d for d in ('server', 'client', 'one', 'two')]
code = client / 'code'
state = one / 'state'
credential = client / 'jobs.token'
ssh = root / 'fake-ssh'
(root / 'exe').write_text(exe)
shutil.copy(here / 'ssh.py', ssh)
ssh.chmod(0o700)
for host in [server, client, one, two]:
    (host / 'state').mkdir(mode=0o700, parents=True)
    if host in (one, two):
        # A regular build denies this unknown setting even if invoked in
        # error. Never rely on the presence of a file to opt out of Docker.
        policy = '' if real else 'fixture_docker=true\n'
        (host / 'jobs.toml').write_text(policy + """[worker]
enabled=true
pool={cpus=1,memory=134217728}
allowed_images=['busybox']
""")
        if not real:
            missing = subprocess.run([exe, 'jobs', 'agent', '--forced',
                                      '--state', host / 'state', '--config', host / 'jobs.toml'],
                                     input=b'', capture_output=True)
            assert missing.returncode and b'missing synthetic Docker fixture' in missing.stderr
            fake = host / 'state/fixture-docker'
            source = (here / '../../../tracti-jobs/tests/common/docker.py').read_text()
            fake.write_text(source.replace("op, args = args[2]", """if args[2] == 'create':
    (root / 'environment').write_text(json.dumps(dict(os.environ)))
op, args = args[2]"""))
            fake.chmod(0o700)
code.mkdir()
(server / 'jobs.toml').write_text(f"""[orchestrator]
enabled=true
controller_id='{controller}'
tick_ms=150
""")
payload = b'payload, not a credential\n' * (12 if real else 10000)
(code / 'data').write_bytes(payload)
spec = """name: remote
image: busybox
resources: {cpus: 1, memory: 64MiB}
network: none
grace_period: 1
placement: {nodes: [main]}
"""
(code / 'job.yaml').write_text(spec + """command: [sh, -c, 'cat /work/data | tee /outputs/result']
source: {mode: worktree, include: [data]}
""")
(code / 'sleep.yaml').write_text(spec + "command: [sleep, '300']\nsource: {mode: none}\n")
token = b''


def environment(host):
    return dict(HOME=str(host), TRACTI_DB=str(host / 'usage.db'),
                PATH='/usr/bin:/bin', TRACTI_SSH=str(ssh), TRACTI_TAILSCALE='/usr/bin/false',
                GIT_CEILING_DIRECTORIES=str(client), TMPDIR=str(root),
                TRACTI_JOBS_STATE=str(host / 'state'), TRACTI_JOBS_CONFIG=str(host / 'jobs.toml'),
                TRACTI_DOCKER='/usr/bin/false', TOKIO_WORKER_THREADS='2')


def call(*args, host=client, status=0, trace=False, stdin=None):
    env = environment(host)
    if trace:
        env['TRACTI_LOG'] = 'trace'
    proc = subprocess.run([exe, 'jobs', *args], cwd=code, env=env, input=stdin, capture_output=True)
    if token and args[0] != 'token':
        assert token not in proc.stderr and token not in proc.stdout
    if trace:
        compact = re.sub(rb'\s', b'', proc.stderr.lower())
        for i in range(len(token) - 7):
            part = token[i:i+8]
            assert part not in proc.stderr
            assert part.hex().encode() not in compact
    assert proc.returncode == status, (args, proc.returncode, proc.stderr[-500:])
    return proc


def api(*args, **kw):
    return json.loads(call(*args, '--json', **kw).stdout)


def docker(*args):
    return subprocess.check_output(['/usr/bin/docker', '--host=unix:///var/run/docker.sock', *args])


def containers():
    return docker('ps', '-aq', '--no-trunc', '--filter', 'label=tracti.controller=' + controller).split()


def until(job, allowed):
    while True:
        detail = api('show', str(job))
        current = detail['job']['state']
        if current in allowed:
            return detail
        assert current in ['queued', 'dispatching', 'uncertain', 'running'], current
        time.sleep(.05)


def marker(file):
    while not file.exists():
        assert serving.poll() is None
        time.sleep(.02)


def terminal_logs(raw):
    master, slave = pty.openpty()
    tty.setraw(slave)
    args=[exe,'jobs','logs','1'] + (['--raw'] if raw else [])
    proc=subprocess.Popen(args,cwd=code,env=environment(client),stdout=slave,stderr=subprocess.PIPE)
    os.close(slave)
    output=bytearray()
    try:
        while part := os.read(master, 4096):
            output.extend(part)
    except OSError as e:
        assert e.errno == errno.EIO
    finally:
        os.close(master)
    assert proc.wait() == 0
    return bytes(output)


def setup():
    global token
    token = call('token', host=server).stdout.strip()
    assert len(token) == 64 and api('token', host=server).encode() == token
    pub = call('key', host=server).stdout.strip().decode()
    assert pub == api('key', host=server)
    line = call('worker', 'authorize', pub, '--config', one / 'jobs.toml', '--state', state).stdout.decode()
    assert line == (f'''restrict,command="'{exe}' jobs agent --forced --config '{one}/jobs.toml' --state '{state}'" {pub}\n''')
    call('worker', 'authorize', pub + '\n' + pub, status=1)
    call('worker', 'authorize', pub, '--state', 'relative', status=1)
    credential.write_bytes(token + b'\n')
    credential.chmod(0o600)


# Forward real HTTP requests, but lose replies after the server commits.
# A fresh client retry must reuse exactly the same key or chunk offset.
class LoseReplies(http.server.BaseHTTPRequestHandler):
    dropped = set()
    offsets = []
    keys = []

    def log_message(self, *args):
        pass

    def forward(self):
        body = self.rfile.read(int(self.headers.get('Content-Length', 0)))
        conn = http.client.HTTPConnection('127.0.0.1', port)
        conn.request(self.command, self.path, body, {
            'Authorization': self.headers['Authorization'], 'Content-Type': 'application/json'})
        response = conn.getresponse()
        data = response.read()
        conn.close()
        tag = None
        if self.command == 'POST' and self.path == '/v1/jobs':
            self.keys.append(json.loads(body)['idempotency_key'])
            tag = 'submit'
        elif self.command == 'PUT':
            offset = json.loads(body)['offset']
            self.offsets.append(offset)
            if offset == 65536:
                tag = 'upload'
        elif '/output?' in self.path and 'offset=65536' in self.path:
            tag = 'fetch'
        if tag and tag not in self.dropped and response.status == 200:
            self.dropped.add(tag)
            self.close_connection = True
            return
        self.send_response(response.status)
        for key in ('x-tracti-job', 'x-tracti-attempt'):
            if value := response.getheader(key):
                self.send_header(key, value)
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_POST = do_PUT = do_GET = forward


def lifecycle():
    if not real:
        for cmd in ('put_artifact', 'read_output', 'logs'):
            (one / ('drop-' + cmd)).touch()
        (state / 'fault').write_text('exit:0')
    # A client credential accidentally named in a source snapshot or in
    # otherwise public metadata must never reach the spool or container.
    (code / 'data').write_bytes(b'x' * 65000 + token)
    call('submit','-f','job.yaml',status=1)
    (code / 'data').write_bytes(payload)
    (code / 'leak.yaml').write_text((code / 'job.yaml').read_text() + "env: {PUBLIC: '" + token.decode() + "'}\n")
    call('submit','-f','leak.yaml',status=1)
    assert not api('list')
    assert api('plan', '-f', 'job.yaml')['candidates'] == ['main']
    with http.server.HTTPServer(('127.0.0.1', 0), LoseReplies) as proxy:
        thread = threading.Thread(target=proxy.serve_forever, daemon=True)
        thread.start()
        via = ['--remote', f'http://127.0.0.1:{proxy.server_port}']
        try:
            call('list', *via, status=1)
            call('remote', 'add', via[-1], stdin=token)
            job = api('submit', '-f', 'job.yaml', *via)
            assert job['id'] == 1 and job['context']['submitter'] == 'owner' and job['context']['transport'] == 'loopback'
            assert len(set(LoseReplies.keys)) == 1 and len(LoseReplies.keys) == 2
            assert len(api('list')) == 1
            assert api('wait', '1')['job']['state'] == 'succeeded'
            if not real:
                cid = (state / 'starts').read_text().strip()
                (state / (cid + '.log')).write_bytes(payload)
                (state / 'outputs/1/result').write_bytes(payload)
                assert token not in (state / 'environment').read_bytes()
                assert token not in (state / 'calls').read_bytes()
                assert token not in (state / (cid + '.container')).read_bytes()
            assert call('logs', '1', '--follow').stdout == payload
            manifest = api('fetch', '1', '--to', 'verified', *via)
            assert manifest['files'][0]['sha256']
            assert (code / 'verified/result').read_bytes() == payload
        finally:
            proxy.shutdown()
            thread.join()
    if not real:
        calls = [json.loads(line)[2] for line in (state / 'calls').read_text().splitlines()]
        assert calls.count('logs') == 2  # once per SSH session including replay
        assert LoseReplies.dropped == {'upload', 'submit', 'fetch'}
        assert LoseReplies.offsets[:3] == [0, 65536, 65536]
        records = [line.split() for line in (one / 'requests').read_text().splitlines()]
        for name in ('put_artifact', 'logs', 'read_output'):
            chunks = [(pid, offset) for pid, cmd, offset in records if cmd == name]
            assert [offset for _, offset in chunks[:3]] == ['0', '65536', '65536'], chunks
            assert chunks[0][0] == chunks[1][0] != chunks[2][0]
            assert len(set(pid for pid, _ in chunks)) == 2
        unsafe = b'ok\t\n\x1b[2J\x07\x80\r' + 'é'.encode()
        (state / (cid + '.log')).write_bytes(unsafe)
        assert call('logs','1').stdout == unsafe
        assert terminal_logs(True) == unsafe
        safe = terminal_logs(False)
        assert safe.startswith(b'ok\t\n') and safe.endswith('é'.encode())
        assert not any(x in safe for x in [b'\x1b', b'\x07', b'\x80', b'\r'])
        assert base64.b64decode(api('logs', '1')['bytes']) == unsafe
        (one / 'corrupt').touch()
        assert b'SHA-256' in call('fetch', '1', '--to', 'corrupt', status=1).stderr
        assert not (code / 'corrupt/result').exists()
        (one / 'corrupt').unlink()
        (state / 'fault').unlink()
    assert api('rm', '1') is None
    api('submit', '-f', 'sleep.yaml')
    until(2, ['running'])
    assert api('cancel', '2')['state'] == 'cancelled'
    call('wait', '2', status=130)
    api('rm', '2')
    assert api('drain', 'main')['draining']
    job = api('submit', '-f', 'sleep.yaml')
    assert api('cancel', str(job['id']))['state'] == 'cancelled'
    assert not api('resume', 'main')['draining']
    api('rm', str(job['id']))
    assert api('nodes', 'remove', 'main') is None


def faults():
    api('nodes', 'add', 'down', '--ssh', 'user@two')
    for flag in ('refuse', 'bad-key', 'skew'):
        (two / flag).touch()
        probe = api('nodes','probe')[0]
        if flag == 'skew':
            assert probe['probe']['protocol'] == 42 and probe['blocked'] == 'protocol_mismatch'
        else:
            assert not probe['probe']['reachable']
        (two / flag).unlink()
    (two / 'hold').touch()
    marker(two / 'held')
    # Do not release that inspection until the other worker has run jobs.
    for i, fault in enumerate(('drop', 'garbage', 'hang'), 1):
        (one / 'failure').write_text(fault)
        job = str(api('submit', '-f', 'sleep.yaml')['id'])
        if fault == 'hang':
            marker(one / 'hung')
            assert api('show', job)['job']['state'] == 'dispatching'
            (one / 'hung').unlink()
        detail = until(job, ['uncertain'])
        assert len(detail['attempts']) == 1
        assert len((state / 'starts').read_text().splitlines()) == i
        (one / 'failure').unlink()
        call('resolve-lost', job + '.1', '--force', '--yes', status=1)
        if fault == 'garbage':
            assert api('resolve-lost', job + '.1', '--yes')['state'] == 'manually_lost'
        (one / 'hold').unlink()
        if fault != 'garbage':
            assert len(until(job, ['running'])['attempts']) == 1
            assert api('cancel', job)['state'] == 'cancelled'
        api('rm', job)
    starts = (state / 'starts').read_text().splitlines()
    assert starts == [f'{job:056x}00000001' for job in range(1, 4)], starts
    (two / 'hold').unlink()


def prewrite():
    # Start with an empty journal and exactly one enrolled route. The
    # initial inspection cannot answer before the submission and chmod.
    marker(one / 'held')
    job = str(api('submit', '-f', 'sleep.yaml')['id'])
    key = server / 'state/orchestrator/jobs_ed25519'
    key.chmod(0o640)
    (one / 'hold').unlink()
    while True:
        detail = api('show', job)
        assert detail['job']['state'] in ('queued', 'dispatching')
        if detail['attempts'] and detail['attempts'][0]['state'] == 'not_sent':
            break
        time.sleep(.02)
    assert not (state / 'starts').exists()
    assert 'launch' not in (one / 'requests').read_text()
    key.chmod(0o600)
    attempts = until(job, ['running'])['attempts']
    assert [(a['id']['number'], a['state']) for a in attempts] == [(1, 'not_sent'), (2, 'running')]
    assert api('cancel', job)['state'] == 'cancelled'
    api('rm', job)
    starts = (state / 'starts').read_text().splitlines()
    calls = [json.loads(line) for line in (state / 'calls').read_text().splitlines()]
    expected = f'{int(job):056x}00000002'
    assert [args[-1] for args in calls if args[2] == 'start'] == starts == [expected], starts
    assert (one / 'requests').read_text().count(' launch ') == 1
    assert sum(args[2] == 'create' for args in calls) == 1


setup()
if real:
    assert not containers()
log = (server / 'log').open('wb')
serving = subprocess.Popen([exe, 'serve', '--listen', '127.0.0.1:0', '--no-poll',
                            '--no-pull', '--machine', 'fixture'],
                           cwd=server, env=environment(server), stderr=log)
try:
    while True:
        assert serving.poll() is None
        m = re.search(rb' on 127\.0\.0\.1:(\d+)', (server / 'log').read_bytes())
        if m:
            break
        time.sleep(.02)
    port = int(m[1])
    url = f'http://127.0.0.1:{port}'
    (client / 'jobs.toml').write_text(f"[client]\norchestrator='{url}'\n")
    while True:
        conn = http.client.HTTPConnection('127.0.0.1', port)
        conn.request('GET', '/v1/jobs', headers={'Authorization': 'Bearer ' + token.decode()})
        reply = conn.getresponse()
        data = reply.read()
        conn.close()
        if reply.status == 200:
            break
        assert reply.status == 404, reply.status
        time.sleep(.02)
    # Even the legacy token next to jobs.toml cannot authorize a new URL.
    call('list', status=1)
    call('remote', 'add', url, stdin=token + b'\n')
    credential = client / ('jobs-' + hashlib.sha256(url.encode()).hexdigest() + '.token')
    assert credential.stat().st_mode & 0o777 == 0o600
    assert url.encode() in call('list', trace=True).stderr
    # Even with a remote selected, foreground runs look up the local
    # queue. This client has no local controller and must never enqueue.
    assert b'local orchestrator' in call('run','--local','-f','job.yaml','--remote',url,status=1).stderr
    credential.chmod(0o640)
    call('list', status=1)
    credential.chmod(0o600)
    old = token
    token = call('token', '--rotate', host=server).stdout.strip()
    assert token != old
    call('list', status=1)
    call('remote', 'add', url, stdin=token)
    if scenario == 'fake':
        archive = b'x' * (65536 - 15) + token + b'after'
        digest = hashlib.sha256(archive).hexdigest()
        for start in (0,65536):
            data = json.dumps(dict(sha256=digest,offset=start,bytes=base64.b64encode(archive[start:start+65536]).decode(),last=bool(start)))
            conn = http.client.HTTPConnection('127.0.0.1', port)
            conn.request('PUT','/v1/jobs/artifact',data,{'Authorization':'Bearer ' + token.decode(),'Content-Type':'application/json'})
            reply = conn.getresponse()
            assert reply.status == (400 if start else 200)
            assert token not in reply.read()
            conn.close()
        assert not list((server / 'state/orchestrator/snapshots').glob(digest+'*'))
    for bad in ['-bad', 'user@bad\tname', 'user@bad\x01', 'user@' + 'z'*400]:
        call('nodes', 'add', 'box', '--ssh=' + bad, status=1)
    if scenario == 'prewrite':
        (one / 'hold').touch()
    api('nodes', 'add', 'main', '--ssh', 'user@one')
    assert 'probe' not in api('nodes')[0]
    probe = api('nodes', 'probe')[0]['probe']
    assert probe['enabled'] and probe['enrolled'] and probe['docker'] and probe['protocol'] == 1
    assert not (root / 'untrusted').exists()
    if scenario == 'faults':
        faults()
    elif scenario == 'prewrite':
        prewrite()
    else:
        lifecycle()
    assert not list((client / 'state').iterdir())
    assert not (root / 'untrusted').exists()
    assert not real or not containers()
finally:
    for host in (one, two):
        for flag in ('hold', 'hung'):
            (host / flag).unlink(missing_ok=True)
    serving.terminate()
    serving.wait()
    log.close()
    if real:
        for cid in containers():
            docker('rm', '--force', '--volumes', cid)
        assert not containers()
    assert token not in (server / 'log').read_bytes()
