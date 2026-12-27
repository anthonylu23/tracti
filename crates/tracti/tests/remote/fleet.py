"""CLI -> ephemeral loopback TLS -> scheduler -> fake ssh -> locked agent."""
import errno
import base64
import hashlib
import pty
import tty
import jobs_tls
import http.server
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import sys
import tempfile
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
# Force probes dial only this loopback listener in the integration build.
tcp = socket.socket()
tcp.bind(('127.0.0.1', 0))
tcp.listen(128)
controller = 'tracti-test-3a-' + root.name
server, client, one, two = [root / d for d in ('server', 'client', 'one', 'two')]
code = client / 'code'
state = one / 'state'
credential = client / 'jobs.token'
ssh = root / 'fake-ssh'
(root / 'exe').write_text(exe)
(root / 'bad-env').write_text('exit 97\n')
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
            if scenario == 'table':
                source = source.replace("Runtimes={'runc': {}}", "Runtimes={'runc': {}, 'nvidia': {}}")
            fake.write_text(source.replace("op, args = args[2]", """if args[2] == 'create':
    (root / 'environment').write_text(json.dumps(dict(os.environ)))
op, args = args[2]"""))
            fake.chmod(0o700)
code.mkdir()
(server / 'jobs.toml').write_text(f"""[orchestrator]
enabled=true
controller_id='{controller}'
tick_ms={30000 if scenario=="first" else 150}
max_queued_per_submitter={1 if scenario=="fake" else 32}
retention_secs={0 if scenario=='stalls' else 604800}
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
jobs_tls.Connection.directory = server / 'state/orchestrator/tls'
token = pin = b''


def registration():
    return b'tj1.' + token + b'.' + pin

formats = '\u061c\u200e\u200f\u200b\u200d\ufeff\U000e007f'


tailscale = root / 'tailscale'
tailscale.write_text('#!/bin/sh\ncat "$TMPDIR/tailscale.json"\n')
tailscale.chmod(0o700)


def environment(host):
    return dict(HOME=str(host), TRACTI_DB=str(host / 'usage.db'),
                TRACTI_CONFIG=str(host/'config.toml'), XDG_CONFIG_HOME=str(host/'config'), XDG_DATA_HOME=str(host/'data'),
                LC_ALL='en_US.UTF-8', LANG='en_US.UTF-8',
                SHELL='/bin/false', ENV=str(root/'bad-env'), BASH_ENV=str(root/'bad-env'),
                PATH='/usr/bin:/bin', TRACTI_SSH=str(ssh), TRACTI_TAILSCALE=str(tailscale) if scenario == 'advice' else '/usr/bin/false',
                GIT_CEILING_DIRECTORIES=str(client), TMPDIR=str(root),
                TRACTI_JOBS_STATE=str(host / 'state'), TRACTI_JOBS_CONFIG=str(host / 'jobs.toml'),
                TRACTI_TEST_SSH_TCP=f'127.0.0.1:{tcp.getsockname()[1]}',
                TRACTI_TEST_SSH_EXPIRY=str(root/'deadline'), TRACTI_DOCKER='/usr/bin/false', TOKIO_WORKER_THREADS='2')


def check_trace(trace, *fields):
    # A single run can log over 300,000 distinct eight-digit hex windows
    # in rustls handshake fields. Check 16 digits everywhere, including
    # those fields, and keep the eight-digit check for all other output.
    # Also check hex dumps of eight ASCII bytes across whitespace.
    assert trace.strip(), 'empty trace'
    trace = trace.lower()
    assert not re.search(rb'bearer [0-9a-f]', trace), 'partial authorization header in trace'
    assert b'private-test-value' not in trace, 'test secret in trace'
    assert b'begin openssh private key' not in trace, 'worker key in trace'
    for marker in (b'/v1/jobs', b'?attempt=', b'?path=', b'payload, not a credential',
                   b'trace-denied', b'trace-malformed', b'cat /work/data', b'trace-body',
                   base64.b64encode(payload[:18]).lower()):
        assert marker not in trace, 'request path or payload in trace'
    key = (jobs_tls.Connection.directory / 'key.der').read_bytes()
    # PKCS#8 embeds an ECPrivateKey sequence whose first two fields
    # are version 1 and a 32-byte privateKey OCTET STRING.
    scalar = key.split(b'\x02\x01\x01\x04\x20', 1)[1][:32]
    assert len(scalar) == 32
    compact = re.sub(rb'\s', b'', trace)
    for secret in (key, scalar, *worker_key):
        assert secret.lower() not in trace and secret.hex().encode() not in compact
        assert base64.b64encode(secret).lower() not in compact
    for i in range(len(scalar) - 7):
        assert scalar[i:i+8].lower() not in trace
        assert scalar[i:i+8].hex().encode() not in compact
    fields = (*fields, scalar.hex().encode())
    short = b''.join(re.sub(rb'[0-9a-f]{64,}', b'-', line)
                     if b'rustls::' in line else line
                     for line in trace.splitlines(keepends=True))
    for field in fields:
        assert len(field) == 64
        assert base64.b64encode(field).lower() not in compact
        assert base64.b64encode(bytes.fromhex(field.decode())).lower() not in compact
        for i in range(len(field) - 15):
            assert field[i:i+16] not in trace
        for i in range(len(field) - 7):
            part = field[i:i+8]
            assert part not in short and part.hex().encode() not in compact


def call(*args, host=client, status=0, trace=False, stdin=None):
    env = environment(host)
    if trace:
        env['TRACTI_LOG'] = 'trace'
    proc = subprocess.run([exe, 'jobs', *args], cwd=code, env=env, input=stdin, capture_output=True)
    if token and args[0] != 'token':
        assert token not in proc.stderr and token not in proc.stdout
        assert pin not in proc.stderr and pin not in proc.stdout
    if trace:
        assert b' TRACE ' in proc.stderr, 'missing client trace event'
        if args[0] == 'token':
            fields = proc.stdout.strip().split(b'.')[1:]
            if token:
                fields.append(token)
            check_trace(proc.stderr, *fields)
        else:
            check_trace(proc.stderr, token, pin)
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


def remove(job):
    assert api('rm',job) is None
    while any(str(j['id']) == job for j in api('list')):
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
    global token, pin, worker_key
    pub = call('key', host=server).stdout.strip().decode()
    assert pub == api('key', host=server)
    # Unencrypted OpenSSH Ed25519 stores a 64-byte seed + public key
    # immediately after the length-prefixed public key.
    pem = (server / 'state/orchestrator/jobs_ed25519').read_bytes()
    blob = base64.b64decode(b''.join(pem.splitlines()[1:-1]), validate=True)
    public = base64.b64decode(pub.split()[1])[-32:]
    private = blob.split(b'\0\0\0\x20' + public + b'\0\0\0\x40', 1)[1][:64]
    assert len(private) == 64 and private[32:] == public
    worker_key = (blob, private, private[:32])
    prefix, token, pin = call('token', host=server, trace=True).stdout.strip().split(b'.')
    assert prefix == b'tj1' and len(token) == len(pin) == 64
    assert api('token', host=server).encode() == registration()
    assert hashlib.sha256((jobs_tls.Connection.directory / 'cert.der').read_bytes()).hexdigest().encode() == pin
    line = call('worker', 'authorize', pub, '--config', one / 'jobs.toml', '--state', state).stdout.decode()
    assert line == (f'''restrict,command="'{exe}' jobs agent --forced --config '{one}/jobs.toml' --state '{state}'" {pub}\n''')
    call('worker', 'authorize', pub + '\n' + pub, status=1)
    call('worker', 'authorize', pub, '--state', 'relative', status=1)
    credential.write_bytes(token + b'\n')
    credential.chmod(0o600)


# Forward real HTTP requests, but lose replies after the server commits.
# A fresh client retry must reuse exactly the same key or chunk offset.
class LoseReplies(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    dropped = set()
    offsets = []
    keys = []
    fault = None
    received = 0

    def log_message(self, *args):
        pass

    def forward(self):
        type(self).received += 1
        body = self.rfile.read(int(self.headers.get('Content-Length', 0)))
        conn = jobs_tls.Connection('127.0.0.1', port)
        old = self.fault == 'legacy-list' and self.path.startswith('/v1/jobs?')
        conn.request(self.command, '/v1/jobs' if old else self.path, body, {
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
        fault = self.fault
        if old:
            rows = json.loads(data)
            for row in rows:
                row.pop('summary')
            data = json.dumps(rows).encode()
        if fault == 'wrong-row' and self.path.startswith('/v1/jobs?'):
            rows=json.loads(data)
            rows[0]['summary']['last_attempt']['id']['job'] += 1
            data=json.dumps(rows).encode()
        if fault == 'interrupt' and self.path.endswith('/drain'):
            assert response.status == 200
            self.close_connection = True
            return
        if self.path.endswith('/drain'):
            if fault == 'length':
                self.send_response(200)
                self.send_header('Content-Length', '0')
                self.send_header('Content-Length', '1')
                self.end_headers()
                return
            if fault == 'syntax':
                data = b'!'
            if fault == 'identity':
                data = json.dumps(dict(json.loads(data), name='other')).encode()
        if fault == 'error':
            data = json.dumps(dict(kind='internal', message='agent\x1b[2J\r\x07' + formats)).encode()
        elif fault == 'node' and self.path.endswith('/nodes'):
            nodes = json.loads(data)
            nodes[0]['worker_id'] = 'worker\x1b[3J\r\x07' + formats
            nodes[0]['name'] = 'main\x1b[2J\r\x07' + formats
            data = json.dumps(nodes).encode()
        elif fault in ('job', 'attempt', 'digest') and self.path == '/v1/jobs/1':
            detail = json.loads(data)
            if fault == 'job':
                detail['job']['id'] = 2
            elif fault == 'attempt':
                detail['attempts'][0]['id']['job'] = 2
            else:
                detail['attempts'][0]['digest'] = '0' * 64
            data = json.dumps(detail).encode()
        self.send_response(500 if fault == 'error' else response.status)
        for key in ('x-tracti-job', 'x-tracti-attempt'):
            if value := response.getheader(key):
                if fault == 'number' and key == 'x-tracti-attempt' and '/output?' in self.path:
                    value = '99'
                self.send_header(key, value)
        size = 131073 if fault == 'oversize' and '/output?' in self.path else len(data)
        self.send_header('Content-Length', str(size))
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
    assert api('plan', '-f', 'job.yaml', trace=True)['candidates'] == ['main']
    with jobs_tls.Server(('127.0.0.1', 0), LoseReplies) as proxy:
        thread = threading.Thread(target=proxy.serve_forever, daemon=True)
        thread.start()
        via = ['--remote', f'https://127.0.0.1:{proxy.server_port}']
        try:
            call('list', *via, status=1)
            assert LoseReplies.received == 0
            call('remote', 'add', via[-1], stdin=registration())
            job = api('submit', '-f', 'job.yaml', *via, trace=True)
            assert job['id'] == 1 and job['context']['submitter'] == 'owner' and job['context']['transport'] == 'loopback'
            assert len(set(LoseReplies.keys)) == 1 and len(LoseReplies.keys) == 2
            assert len(api('list')) == 1
            assert api('wait', '1')['job']['state'] == 'succeeded'
            before=LoseReplies.received
            assert b'main' in call('list',*via).stdout
            assert LoseReplies.received==before+1
            assert not api('list','--finished-limit','0')
            rows=api('list','--state','running','--state','succeeded','--newest-first')
            assert rows[0]['summary']['last_attempt']['exit']['code']==0
            assert api('nodes')[0]['capacity']['cpus']==1
            assert api('stats','--since','all')['nodes']['main']['attempts']=={'succeeded':1}
            assert b'core' in call('stats','--since','1d').stdout.lower()
            LoseReplies.fault='legacy-list'
            assert not api('list','--finished-limit','0',*via)
            assert api('list','--state','succeeded',*via)[0]['id']==1
            LoseReplies.fault='wrong-row'
            assert b'identity mismatch' in call('list','--newest-first',*via,status=1).stderr
            LoseReplies.fault=None
            if not real:
                cid = (state / 'starts').read_text().strip()
                (state / (cid + '.log')).write_bytes(payload)
                (state / 'outputs/1/result').write_bytes(payload)
                assert token not in (state / 'environment').read_bytes()
                assert token not in (state / 'calls').read_bytes()
                assert token not in (state / (cid + '.container')).read_bytes()
            assert call('logs', '1', '--follow', trace=True).stdout == payload
            manifest = api('fetch', '1', '--to', 'verified', *via, trace=True)
            assert manifest['files'][0]['sha256']
            assert (code / 'verified/result').read_bytes() == payload
            if not real:
                for fault in ('job', 'attempt', 'digest', 'number', 'oversize'):
                    LoseReplies.fault = fault
                    err = call('fetch', '1', '--to', fault, *via, status=1).stderr
                    expected = {'number': b'framing', 'oversize': b'too large'}.get(fault, b'identity mismatch')
                    assert expected in err, err
                    assert not (code / fault / 'result').exists()
                for fault in ('node', 'error'):
                    LoseReplies.fault = fault
                    result = call('nodes', *via, status=int(fault == 'error'))
                    text = result.stderr + result.stdout
                    assert b'[2J' in text and not any(x in text for x in [b'\x1b', b'\x07', b'\r'])
                    assert all(c.encode() not in text for c in formats)
                    if fault == 'node':
                        assert rb'worker\u{1b}[3J' in result.stdout
                for fault in ('interrupt', 'length', 'syntax', 'identity'):
                    LoseReplies.fault = fault
                    msg = call('drain', 'main', *via, status=1).stderr
                    assert b'outcome pending or unknown' in msg and b'nodes' in msg, msg
                    assert api('nodes')[0]['draining']
                    api('resume', 'main')
                LoseReplies.fault = None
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
        unsafe = b'ok\t\n\x1b[2J\x07\x80\r' + (formats + '\u2028\u2029é').encode()
        (state / (cid + '.log')).write_bytes(unsafe)
        assert call('logs','1').stdout == unsafe
        assert terminal_logs(True) == unsafe
        safe = terminal_logs(False)
        assert all(c.encode() not in safe for c in formats + '\u2028\u2029')
        assert safe.startswith(b'ok\t\n') and safe.endswith('é'.encode())
        assert not any(x in safe for x in [b'\x1b', b'\x07', b'\x80', b'\r'])
        log=api('logs', '1')
        assert base64.b64decode(log['bytes']) == unsafe and log['total']==len(unsafe)
        # LogQuery::length uses an empty EOF read at the largest offset.
        conn = jobs_tls.Connection('127.0.0.1', port)
        conn.request('GET', f'/v1/jobs/1/logs?attempt=1&offset={2**64-1}&limit=1',
                     headers={'Authorization': 'Bearer ' + token.decode()})
        response = conn.getresponse()
        assert response.status == 200
        length = json.loads(response.read())
        conn.close()
        assert length['bytes'] == '' and length['total'] == len(unsafe)
        assert length['eof'] and length['next_offset'] == 2**64-1
        (one / 'corrupt').touch()
        assert b'SHA-256' in call('fetch', '1', '--to', 'corrupt', status=1).stderr
        assert not (code / 'corrupt/result').exists()
        (one / 'corrupt').unlink()
        (state / 'fault').unlink()
    remove('1')
    api('submit', '-f', 'sleep.yaml')
    until(2, ['running'])
    if not real:
        # The younger job finishes first. Exercise filtering over raw HTTP
        # so a client-side fallback cannot conceal a missing server filter.
        younger = api('submit', '-f', 'sleep.yaml')['id']
        assert api('cancel', str(younger))['state'] == 'cancelled'
    assert api('cancel', '2')['state'] == 'cancel_requested'
    call('wait', '2', status=130)
    if not real:
        def listed(query):
            conn = jobs_tls.Connection('127.0.0.1', port)
            conn.request('GET', '/v1/jobs?' + query, headers={'Authorization': 'Bearer ' + token.decode()})
            reply = conn.getresponse()
            assert reply.status == 200
            rows = json.loads(reply.read())
            conn.close()
            return [row['id'] for row in rows]

        assert listed('states=running') == []
        assert listed('states=running&states=cancelled&newest_first=true') == [younger, 2]
        assert listed('states=cancelled&finished_limit=1&newest_first=true') == [2]
        remove(str(younger))
    remove('2')
    assert api('drain', 'main')['draining']
    job = api('submit', '-f', 'sleep.yaml', '--key', 'shared-owner')
    if not real:
        local = api('submit', '-f', 'sleep.yaml', '--key', 'shared-owner', host=server)
        # The scheduler can update the pending reason between these two reads.
        assert local['id'] == job['id'] and local['context'] == job['context']
        assert len(api('list')) == 1
        assert b'queue limit' in call('submit', '-f', 'sleep.yaml', host=server, status=1).stderr
    assert api('cancel', str(job['id']))['state'] == 'cancelled'
    assert not api('resume', 'main')['draining']
    api('rm', str(job['id']))
    assert api('nodes', 'remove', 'main') is None


def diagnostics():
    (two / 'noisy').touch()
    result = call('nodes','add','noisy','--ssh','user@two')
    assert b'do-not-echo' not in result.stderr + result.stdout
    assert api('nodes','probe')[0]['probe']['reachable']
    (two / 'noisy').unlink()
    api('nodes','remove','noisy')
    flag = two / 'diagnostic'
    cases = [
        ('ssh: Could not resolve hostname two: Name or service not known', b'name does not resolve'),
        ('ssh: connect to host two port 22: No route to host', b'no route'),
        ('ssh: connect to host two port 22: Connection refused', b'connection refused'),
        ('ssh: connect to host two port 22: Connection timed out', b'connection timed out'),
        ('No ED25519 host key is known for two and you have requested strict checking.\nHost key verification failed.', b'host key is not known'),
        ('@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\nHost key for two has changed and you have requested strict checking.\nHost key verification failed.', b'host key changed'),
        ('user@two: Permission denied (publickey).', b'authentication was refused'),
        ('garbage', b'tracti jobs agent'),
        ('missing', b'tracti jobs agent'),
    ]
    for probe in [False, True]:
        if probe:
            api('nodes','add','down','--ssh','user@two')
        for text, message in cases:
            flag.write_text(text)
            result = call('nodes','probe') if probe else call('nodes','add','down','--ssh','user@two',status=1)
            output = result.stdout + result.stderr
            assert b'do-not-echo' not in output and b'ED25519' not in output
            assert message in output, (probe, message)
            if 'port 22:' in text:
                assert b'loopback' in output and b'127.0.0.1' not in result.stdout
            if probe:
                detail = api('nodes','probe')[0]['probe']
                assert not detail['reachable'] and message.decode() in detail['diagnostic']
            flag.unlink()
        (two/'skew').touch()
        if not probe:
            assert b'wrong version' in call('nodes','add','down','--ssh','user@two',status=1).stderr
        else:
            assert b'wrong version' in call('nodes','probe').stdout
        (two/'skew').unlink()


def advice():
    status = root / 'tailscale.json'
    def set_peer(ip,keys):
        status.write_text(json.dumps({'Peer':{'peer':{'TailscaleIPs':[ip], 'sshHostKeys':keys}}}))
    set_peer('127.0.0.1',['ssh-ed25519 fake-host-key'])
    for result in [call('nodes','add','down','--ssh','user@two'),call('nodes','probe')]:
        output = result.stdout + result.stderr
        assert output.count(b'Tailscale SSH') == 1
        for term in [b'authorized_keys', b'PATH', b'default', b"tailnet"]:
            assert term in output
        assert b'fake-host-key' not in output
    assert api('nodes','probe')[0]['probe']['tailscale_ssh']
    for ip,keys in [('127.0.0.2',['ssh-ed25519 other']),('127.0.0.1',[])]:
        set_peer(ip,keys)
        assert b'Tailscale SSH' not in call('nodes','probe').stdout
    status.write_text('not status')
    assert api('nodes','probe')[0]['probe']['reachable']
    status.unlink()
    assert b'Tailscale SSH' not in call('nodes','probe').stdout


def table():
    end = time.monotonic() + 8
    while 'capacity' not in api('nodes')[0]:
        assert time.monotonic() < end
        time.sleep(.05)
    # Hold the next inspection before reading the last successful sample.
    (one / 'hold').touch()
    marker(one / 'held')
    cached = api('nodes')[0]
    assert cached.get('probe',{}).get('observed_at')
    for key in ('reachable','enabled','enrolled','docker','protocol'):
        assert cached['probe'][key]
    assert api('nodes', 'probe')[0]['probe']['nvidia_runtime_registered'] is True
    assert cached['probe'].get('nvidia_runtime_registered') is True, cached
    line = call('nodes').stdout
    assert b'ago' in line and b'inventory' in line
    (one/'refuse').touch()
    assert not api('nodes','probe')[0]['probe']['reachable']
    assert api('nodes')[0]['probe'] == cached['probe']
    (one / 'hold').unlink()
    end = time.monotonic() + 8
    while (failed := api('nodes')[0]).get('blocked') != 'unreachable':
        assert time.monotonic() < end, 'scheduler did not record a failed inspection'
        time.sleep(.05)
    assert failed['probe'] == cached['probe'] and failed['capacity'] == cached['capacity']
    line = call('nodes').stdout
    assert re.search(rb'inventory [0-9]+s ago.*unreachable', line), line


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
        call('resolve-lost', job + '.1', '--force', '--yes', status=1, trace=True)
        if fault == 'garbage':
            assert api('resolve-lost', job + '.1', '--yes', trace=True)['state'] == 'uncertain'
            assert api('show',job)['resolution_requested']['number']==1
        (one / 'hold').unlink()
        if fault == 'garbage':
            call('wait',job,status=126)
        else:
            assert len(until(job, ['running'])['attempts']) == 1
            assert api('cancel', job)['state'] == 'cancel_requested'
            call('wait',job,status=130)
        remove(job)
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
    assert api('cancel', job)['state'] == 'cancel_requested'
    call('wait',job,status=130)
    remove(job)
    starts = (state / 'starts').read_text().splitlines()
    calls = [json.loads(line) for line in (state / 'calls').read_text().splitlines()]
    expected = f'{int(job):056x}00000002'
    assert [args[-1] for args in calls if args[2] == 'start'] == starts == [expected], starts
    assert (one / 'requests').read_text().count(' launch ') == 1
    assert sum(args[2] == 'create' for args in calls) == 1


def waiting(op, count=1):
    while len(list(one.glob('waiting-' + op + '-*'))) < count:
        assert serving.poll() is None
        time.sleep(.02)


def healthy():
    job = str(api('submit','-f','sleep.yaml','--node','other')['id'])
    assert len(until(job,['running'])['attempts']) == 1
    assert api('cancel',job)['state'] == 'cancel_requested'
    call('wait',job,status=130)


def stalls():
    api('nodes','add','other','--ssh','user@two')
    job = str(api('submit','-f','sleep.yaml')['id'])
    until(job,['running'])
    (one / 'stall-stop').touch()
    (one / 'stall-collect').touch()
    # Two stalled manifests occupy the per-destination budget. Saturating
    # it must leave admission on a different node and queue control live.
    def manifest():
        conn=jobs_tls.Connection('127.0.0.1',port)
        conn.request('GET',f'/v1/jobs/{job}/attempts/1/outputs',headers={'Authorization':'Bearer '+token.decode()})
        reply=conn.getresponse()
        reply.read()
        conn.close()
        return reply.status
    (one/'stall-output_manifest').touch()
    readers=[threading.Thread(target=manifest,daemon=True) for _ in range(2)]
    for r in readers:
        r.start()
    waiting('output_manifest',2)
    assert manifest() == 503
    (code / 'any.yaml').write_text((code / 'sleep.yaml').read_text().replace('placement: {nodes: [main]}', ''))
    pinned = api('plan', '-f', 'any.yaml', '--node', 'other')
    assert pinned['candidates'] == ['other']
    any_node = api('plan', '-f', 'any.yaml')
    assert any_node['candidates'] == ['other'] and any_node['excluded']['main'] == 'unreachable', any_node
    probed = {n['name']: n for n in api('nodes', 'probe')}
    assert probed['other']['probe']['reachable']
    assert not probed['main']['probe']['reachable'] and probed['main']['blocked'] == 'unreachable'
    assert api('list') and api('nodes')
    assert api('cancel',job)['state']=='cancel_requested'
    waiting('stop')
    before=api('show',job)
    for _ in range(3):
        assert api('cancel',job)['state']=='cancel_requested'
    assert api('show',job)==before
    healthy()
    assert (one/'requests').read_text().count(' stop ')==1
    (one/'stall-output_manifest').unlink()
    for r in readers:
        r.join()
    (one/'stall-stop').unlink()
    call('wait',job,status=130)
    api('rm',job)
    waiting('collect')
    healthy()
    assert api('show',job)['collection'] == 'retained'
    assert api('show',job)['removal_requested']
    (one / 'stall-collect').unlink()
    (one / 'stall-put_artifact').touch()
    j = str(api('submit','-f','job.yaml')['id'])
    waiting('put_artifact')
    healthy()
    assert not api('show',j)['attempts']
    assert api('cancel',j)['state'] == 'cancelled'
    (one / 'stall-put_artifact').unlink()


def replace():
    marker(one/'captured')
    # Same ssh destination and worker, different enrollment. Do not use
    # the sampled inventory even if every worker field still matches.
    original=api('nodes')[0]['generation']
    api('nodes','remove','main')
    (one/'hold').touch()
    new=api('nodes','add','main','--ssh','user@one')
    assert original != new['generation']
    marker(one/'held')
    job=str(api('submit','-f','sleep.yaml')['id'])
    (one/'captured').unlink()
    api('nodes','add','other','--ssh','user@two')
    healthy()
    assert not api('show',job)['attempts']
    api('cancel',job)
    (one/'stall-put_artifact').touch()
    (one/'hold').unlink()
    j=str(api('submit','-f','job.yaml')['id'])
    waiting('put_artifact')
    api('nodes','remove','main')
    api('nodes','remove','other')
    (two/'hold').touch()
    api('nodes','add','main','--ssh','user@two')
    marker(two/'held')
    (one/'stall-put_artifact').unlink()
    api('nodes','add','timer','--ssh','user@one')
    # Progress on timer proves that we crossed scheduler ticks.
    timer=str(api('submit','-f','sleep.yaml','--node','timer')['id'])
    until(timer,['running'])
    assert not api('show',j)['attempts']
    assert 'put_artifact' not in (two/'requests').read_text()
    assert (one/'requests').read_text().count(' put_artifact ') == 1
    api('cancel',timer)
    api('cancel',j)
    (two/'hold').unlink()


def raw(method, suffix, data=None):
    conn = jobs_tls.Connection('127.0.0.1', port, timeout=8)
    conn.request(method, '/v1/jobs' + suffix, None if data is None else json.dumps(data),
                 {'Authorization': 'Bearer ' + token.decode(), 'Content-Type': 'application/json'})
    response = conn.getresponse()
    body = response.read()
    conn.close()
    assert token not in body
    return response.status, json.loads(body)


def reuse_archives():
    global token
    # Neither publication is screened against the future credential. Use
    # actual submitters to put complete tar files while no node is present.
    future = os.urandom(32).hex().encode()
    jobs = []
    for publisher in (client, server):
        (code / 'data').write_bytes(b'x' * (65536 - 530) + future + publisher.name.encode())
        job = api('submit', '-f', 'job.yaml', host=publisher)
        assert api('cancel', str(job['id']))['state'] == 'cancelled'
        jobs.append(job)
    (code / 'data').write_bytes(payload)
    assert jobs[0]['resolved']['artifact'] != jobs[1]['resolved']['artifact']
    for job in jobs:
        archive = server / 'state/orchestrator/snapshots' / job['resolved']['artifact']['sha256']
        assert 65536 - 64 < archive.read_bytes().index(future) < 65536
    # Publish exactly the token embedded across the first chunk boundary.
    path = server / 'state/orchestrator/jobs.token'
    stage = path.with_suffix('.new')
    stage.write_bytes(future + b'\n')
    stage.chmod(0o600)
    stage.replace(path)
    token = future
    end = time.monotonic() + 5
    while raw('GET', '')[0] != 200:
        assert time.monotonic() < end
        time.sleep(.02)
    call('remote', 'add', url, stdin=registration())
    for job in jobs:
        resolved = job['resolved']
        status, error = raw('POST', '', dict(spec=resolved['spec'], artifact=resolved['artifact'],
                                            context=job['context'], idempotency_key='reuse-' + str(job['id'])))
        assert status == 400 and 'archive contains a private credential' in error['message'], error
        remove(str(job['id']))
    assert not api('list')
    for large in (2**63, 2**64 - 1):
        assert raw('GET', f'/{large}')[0] == 404


def check_completed(job, op, count):
    # Two successful worker acknowledgements, one Docker effect. Fence
    # stops the second job, Collect removes the first job's container.
    outcome = {'stop': 'stopped', 'collect': 'collected', 'fence': 'fenced'}[op]
    history = one / 'completed'
    completed = history.read_text().splitlines() if history.exists() else []
    assert completed.count(f'{op} {job} {outcome}') == count, completed
    cid = (state / 'starts').read_text().splitlines()[-1]
    effect = 'rm' if op == 'collect' else 'stop'
    calls = [json.loads(line) for line in (state / 'calls').read_text().splitlines()]
    assert sum(c[2] == effect and c[-1] == cid for c in calls) == 1, (op, count)


def restart_after(job, op):
    global serving
    end = time.monotonic() + 15
    while not any(one.glob('waiting-reply-' + op + '-*')):
        assert serving.poll() is None and time.monotonic() < end, op
        time.sleep(.02)
    check_completed(job, op, 1)
    serving.terminate()
    assert serving.wait(timeout=10) == 0
    (one / ('stall-reply-' + op)).unlink()
    serving = start_server(port)
    end = time.monotonic() + 10
    while time.monotonic() < end:
        assert serving.poll() is None
        try:
            if raw('GET', '')[0] == 200:
                return
        except ConnectionRefusedError:
            pass
        time.sleep(.03)
    raise AssertionError('no jobs listener after restart')


def restart():
    secret = state / 'secrets.toml'
    secret.write_text('HF_TOKEN="private-test-value"\n')
    secret.chmod(0o600)
    (code / 'secret.yaml').write_text((code / 'sleep.yaml').read_text() + 'secrets: [HF_TOKEN]\n')
    job = str(api('submit', '-f', 'secret.yaml')['id'])
    until(job, ['running'])
    cid = (state / 'starts').read_text().strip()
    (state / (cid + '.log')).write_bytes(b'visible')
    (one / 'check-secret-logs').touch()
    for offset in (0, 2**64 - 1):
        status, chunk = raw('GET', f'/{job}/logs?attempt=1&offset={offset}&limit=16')
        assert status == 200 and 'total' not in chunk
        assert base64.b64decode(chunk['bytes']) == (b'visible' if offset == 0 else b'')
    assert (one / 'checked-secret-logs').exists()
    (one / 'check-secret-logs').unlink()
    def withheld(*args):
        failure = call(*args, status=1, trace=True)
        assert b'withheld' in failure.stderr and b'literal secret' in failure.stderr
        for bad in (b'private-test-value', b'HF_TOKEN', b'outcome pending', b'unavailable'):
            assert bad not in failure.stderr + failure.stdout

    (state / (cid + '.log')).write_bytes(b'private-test-value')
    withheld('logs', job)
    outputs = state / 'outputs' / job
    (outputs / 'result').write_bytes(b'private-test-value')
    withheld('fetch', job, '--to', 'blocked')
    assert not (code / 'blocked/result').exists()
    (outputs / 'private-test-value').write_bytes(b'safe')
    withheld('fetch', job, '--to', 'blocked-path')
    assert not (code / 'blocked-path').exists()
    (one / 'stall-reply-stop').touch()
    assert api('cancel', job)['state'] == 'cancel_requested'
    restart_after(job, 'stop')
    call('wait', job, status=130)
    assert api('show', job)['job']['state'] == 'cancelled'
    check_completed(job, 'stop', 2)
    (one / 'stall-reply-collect').touch()
    api('rm', job)
    assert api('show', job)['removal_requested']
    restart_after(job, 'collect')
    end = time.monotonic() + 15
    while api('list'):
        assert time.monotonic() < end
        time.sleep(.05)
    check_completed(job, 'collect', 2)
    (one / 'failure').write_text('drop')
    job = str(api('submit', '-f', 'sleep.yaml')['id'])
    until(job, ['uncertain'])
    (one / 'failure').unlink()
    (one / 'stall-reply-fence').touch()
    assert api('resolve-lost', job + '.1', '--yes', trace=True)['state'] == 'uncertain'
    assert api('show', job)['resolution_requested']['number'] == 1
    (one / 'hold').unlink()
    restart_after(job, 'fence')
    call('wait', job, status=126)
    assert api('show', job)['job']['state'] == 'manually_lost'
    check_completed(job, 'fence', 2)
    assert len((state / 'starts').read_text().splitlines()) == 2
    remove(job)


def deadline():
    api('nodes','add','other','--ssh','user@two')
    (one/'failure').write_text('hang')
    job=str(api('submit','-f','sleep.yaml')['id'])
    marker(one/'hung')
    healthy()
    assert api('show',job)['job']['state']=='dispatching'
    # Expire the still-open launch, without releasing its reply.
    (root/'deadline').touch()
    until(job,['uncertain'])
    (root/'deadline').unlink()
    (one/'failure').unlink()
    assert len((state/'starts').read_text().splitlines())==1
    args=['resolve-lost',job+'.1','--force']
    prompt=call(*args,status=1,stdin=b'n\n').stderr
    assert all(x in prompt for x in (b'connection failure',b'timeout',b'host-key failure',b'may still be running'))
    call(*args,'--yes',status=1)
    (one/'bad-key').touch()
    key = server/'state/orchestrator/jobs_ed25519'
    original = key.read_bytes()
    key.write_bytes(b'not a private key\n')
    call(*args,'--yes',status=1)
    key.write_bytes(original)
    (one/'bad-key').unlink()
    for flag in ['refuse', 'permission', 'invalid-key', 'other-exit', 'silent', 'malformed', 'timeout']:
        (one/flag).touch()
        # The synthetic SSH peer sets the deadline marker only after it
        # consumes the complete Hello. Only the authenticated timeout qualifies.
        if flag=='timeout':
            msg=call(*args,stdin=b'n\n',status=1).stderr
            assert b'authenticated SSH probe timed out' in msg, msg
        else:
            call(*args,'--yes',status=1)
        (root/'deadline').unlink(missing_ok=True)
        (one/flag).unlink()
        assert api('show',job)['job']['state']=='uncertain'
    (one/'bad-key').touch()
    path = f'/{job}/attempts/1/'
    status, evidence = raw('POST', path + 'loss-evidence')
    assert status == 200 and evidence == 'host_key_failure'
    (one / 'bad-key').unlink()
    (one / 'timeout').touch()
    status, error = raw('POST', path + 'force-resolve-lost', evidence)
    assert status == 400 and 'loss evidence changed' in error['message'], error
    (root / 'deadline').unlink()
    (one / 'timeout').unlink()
    assert api('show', job)['job']['state'] == 'uncertain'
    assert not (root / 'bad-ssh-environment').exists()
    (one / 'bad-key').touch()
    result=call(*args,'--json',stdin=b'y\n')
    assert b'Evidence: SSH host-key verification failed' in result.stderr
    assert json.loads(result.stdout)['state']=='forced_lost'
    assert api('show',job)['events'][-1]['loss_evidence']=='host_key_failure'
    assert api('show',job)['attempts'][0]['fence_pending']
    api('nodes','remove','main')
    (one/'bad-key').unlink()
    (one/'hold').unlink()
    api('nodes','add','main','--ssh','user@one')
    while api('show',job)['attempts'][0]['fence_pending']:
        time.sleep(.05)
    remove(job)


def locked_defaults():
    # The framing error proves that exec and initialization have finished.
    # It never reaches worker.call, so no account state or policy is opened.
    poison = str(root / 'untrusted')
    env = dict.fromkeys(['HOME', 'PATH', 'XDG_CONFIG_HOME', 'XDG_DATA_HOME', 'XDG_STATE_HOME',
                         'TRACTI_JOBS_CONFIG', 'TRACTI_JOBS_STATE', 'TRACTI_DOCKER'], poison)
    with (root / 'inherited').open('wb') as inherited:
        proc = subprocess.Popen([exe, 'jobs', 'agent', '--forced'], cwd=root, umask=0,
                                env=env, pass_fds=(inherited.fileno(),), stdin=subprocess.PIPE,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        info = Path('/proc') / str(proc.pid)
        try:
            proc.stdin.write(b'\n')
            proc.stdin.flush()
            assert json.loads(proc.stdout.readline())['reply'] == 'invalid'
            assert not (info / 'environ').read_bytes()
            assert (info / 'cwd').readlink() == Path('/')
            assert 'Umask:\t0077' in (info / 'status').read_text()
            for fd in (info / 'fd').iterdir():
                try:
                    assert fd.readlink() != root / 'inherited'
                except FileNotFoundError:
                    pass
        finally:
            stdout, stderr = proc.communicate()
        assert not stdout and proc.returncode == 0 and b"untrusted" not in stderr


if scenario == 'fake':
    locked_defaults()
setup()
bearers = {token}
if real:
    assert not containers()
log = (server / 'log').open('wb')


def start_server(bind_port):
    env = dict(environment(server), HOME=tempfile.mkdtemp(dir=server), TRACTI_LOG='trace')
    env['PATH'] = f'{server}:/usr/bin:/bin'
    config = server / 'jobs.toml'
    settings = re.sub(r'(?m)^listen=.*\n', '', config.read_text())
    config.write_text(settings + f"listen=['127.0.0.1:{bind_port}']\n")
    return subprocess.Popen([exe, 'serve', '--listen', '127.0.0.1:0', '--no-poll',
                             '--no-pull', '--machine', 'fixture'], cwd=server, env=env, stderr=log)


(server / 'nvidia-smi').symlink_to('/usr/bin/false')
serving = start_server(0)
try:
    startup_deadline = time.monotonic() + 15
    while True:
        assert serving.poll() is None and time.monotonic() < startup_deadline
        m = re.search(rb'jobs: listening on 127\.0\.0\.1:(\d+)', (server / 'log').read_bytes())
        if m:
            break
        time.sleep(.02)
    port = int(m[1])
    url = f'https://127.0.0.1:{port}'
    (client / 'jobs.toml').write_text(f"[client]\norchestrator='{url}'\n")
    while True:
        conn = jobs_tls.Connection('127.0.0.1', port)
        conn.request('GET', '/v1/jobs', headers={'Authorization': 'Bearer ' + token.decode()})
        reply = conn.getresponse()
        data = reply.read()
        conn.close()
        if reply.status == 200:
            break
        assert reply.status == 404, reply.status
        time.sleep(.02)
    if scenario == 'fake':
        conn = jobs_tls.Connection('127.0.0.1', port, timeout=3)
        conn.request('POST', '/v1/jobs?trace-denied', b'trace-body', {'Authorization': 'Bearer wrong'})
        assert conn.getresponse().status == 403
        conn.close()
        conn = jobs_tls.Connection('127.0.0.1', port, timeout=3)
        conn.connect()
        conn.sock.sendall(b'GET /v1/jobs?trace-malformed HTTP/1.1\r\ninvalid header\r\n\r\n')
        assert conn.sock.makefile('rb').readline().startswith(b'HTTP/1.1 400')
        conn.close()
    # Even the legacy token next to jobs.toml cannot authorize a new URL.
    call('list', status=1)
    call('remote', 'add', url, stdin=registration() + b'\n', trace=True)
    credential = client / ('jobs-' + hashlib.sha256(url.encode()).hexdigest() + '.token')
    assert credential.stat().st_mode & 0o777 == 0o600
    if scenario == 'fake':
        (client / 'jobs.toml').write_text(f"[client]\norchestrator='  {url}  '\n[orchestrator]\ntick_ms=0\n")
        assert not api('list')
        assert not api('list', '--remote', url)
        (client / 'jobs.toml').write_text(f"[client]\norchestrator='{url}'\n")
    assert url.encode() in call('list', trace=True).stderr
    # Even with a remote selected, foreground runs look up the local
    # queue. This client has no local controller and must never enqueue.
    assert b'local orchestrator' in call('run','--local','-f','job.yaml','--remote',url,status=1).stderr
    credential.chmod(0o640)
    call('list', status=1)
    credential.chmod(0o600)
    old = token
    prefix, token, same = call('token', '--rotate', host=server, trace=True).stdout.strip().split(b'.')
    bearers.add(token)
    assert same == pin and prefix == b'tj1'
    assert token != old
    # Wait for the periodic reader to observe the new credential. A
    # successful new request must be followed by denial of the old one.
    while True:
        conn = jobs_tls.Connection('127.0.0.1', port)
        conn.request('GET', '/v1/jobs', headers={'Authorization': 'Bearer ' + token.decode()})
        reply = conn.getresponse()
        reply.read()
        conn.close()
        if reply.status == 200:
            break
        assert reply.status == 403
        time.sleep(.02)
    call('list', status=1)
    call('remote', 'add', url, stdin=registration())
    if scenario == 'fake':
        archive = b'x' * (65536 - 15) + token + b'after'
        digest = hashlib.sha256(archive).hexdigest()
        for start in (0,65536):
            data = json.dumps(dict(sha256=digest,offset=start,bytes=base64.b64encode(archive[start:start+65536]).decode(),last=bool(start)))
            conn = jobs_tls.Connection('127.0.0.1', port)
            conn.request('PUT','/v1/jobs/artifact',data,{'Authorization':'Bearer ' + token.decode(),'Content-Type':'application/json'})
            reply = conn.getresponse()
            assert reply.status == (400 if start else 200)
            assert token not in reply.read()
            conn.close()
        assert not list((server / 'state/orchestrator/snapshots').glob(digest+'*'))
    for bad in ['-bad', 'user@bad\tname', 'user@bad\x01', 'user@' + 'z'*400]:
        call('nodes', 'add', 'box', '--ssh=' + bad, status=1)
    if scenario == 'restart':
        reuse_archives()
    if scenario in ('first', 'prewrite'):
        (one / 'hold').touch()
    if scenario == 'replace':
        (one / 'old').touch()
    if scenario in ('advice', 'diagnostics'):
        (advice if scenario == 'advice' else diagnostics)()
        sys.exit(0)
    api('nodes', 'add', 'main', '--ssh', 'user@one', trace=True)
    if scenario == 'first':
        end = time.monotonic() + 5
        while not (one / 'held').exists():
            assert time.monotonic() < end, 'no inventory request after enrollment'
            time.sleep(.02)
        row = api('nodes')[0]
        assert 'probe' not in row and 'capacity' not in row
        time.sleep(.1)  # Keep Inspect outstanding beyond the fleet grace period.
        (one / 'hold').unlink()
        while 'capacity' not in (row := api('nodes')[0]):
            assert time.monotonic() < end, 'completed inventory still waiting for a tick'
            time.sleep(.05)
        assert row['probe']['observed_at'] and row['capacity']['cpus'] == 1
        assert row['probe']['nvidia_runtime_registered'] is False
        assert b'ago' in call('nodes').stdout
        sys.exit(0)
    if scenario == 'pending':
        active = str(api('submit', '-f', 'sleep.yaml')['id'])
        until(active, ['running'])
        waiting_job = str(api('submit', '-f', 'sleep.yaml')['id'])
        end = time.monotonic() + 8
        while not any(e['reason'] == 'cpu_pool' for e in api('show', waiting_job)['events']):
            assert time.monotonic() < end
            time.sleep(.05)
        (one / 'hold').touch()
        marker(one / 'held')
        time.sleep(.4)  # More ticks while the next inspection is outstanding.
        detail = api('show', waiting_job)
        assert detail['events'][-1]['reason'] == 'cpu_pool', detail['events']
        assert detail['job']['pending'] == 'cpu_pool'
        assert next(j for j in api('list') if str(j['id']) == waiting_job)['pending'] == 'cpu_pool'
        assert b'cpu pool' in call('list').stdout
        assert b'cpu pool' in call('show', waiting_job).stdout.split(b'Submitted')[0]
        (one / 'hold').unlink()
        api('cancel', active)
        until(waiting_job, ['running'])
        sys.exit(0)
    if scenario == 'table':
        table()
        sys.exit(0)
    hello = lambda: (one / 'requests').read_text().count(' hello ')
    before = hello()
    # A scheduler inventory can arrive immediately. A plain listing
    # never sends Hello and never masquerades as a live probe.
    listing = api('nodes')[0]
    assert 'probe' not in listing or listing['probe'].get('observed_at')
    assert hello() == before
    probe = api('nodes', 'probe', trace=True)[0]['probe']
    assert hello() == before + 1
    assert not (root / 'bad-ssh-environment').exists()
    assert probe['enabled'] and probe['enrolled'] and probe['docker'] and probe['protocol'] == 1
    assert not (root / 'untrusted').exists()
    if scenario == 'restart':
        restart()
    elif scenario == 'faults':
        faults()
    elif scenario == 'replace':
        replace()
    elif scenario == 'stalls':
        stalls()
    elif scenario == 'deadline':
        deadline()
    elif scenario == 'prewrite':
        prewrite()
    else:
        lifecycle()
    assert not list((client / 'state').iterdir())
    assert not (root / 'untrusted').exists()
    assert not real or not containers()
finally:
    for host in (one, two):
        for file in host.glob('stall-*'):
            file.unlink(missing_ok=True)
        for flag in ('hold', 'hung','captured'):
            (host / flag).unlink(missing_ok=True)
    serving.terminate()
    serving.wait()
    log.close()
    if real:
        for cid in containers():
            docker('rm', '--force', '--volumes', cid)
        assert not containers()
    trace = (server / 'log').read_bytes()
    assert b' TRACE ' in trace, 'missing server trace event'
    check_trace(trace, pin, *(bearers | {token}))
