"""Keep the lease check, SQLite writer and upload blocked through server exit."""
import base64
import contextlib
import fcntl
import hashlib
import http.client
from remote import jobs_tls
import json
import os
from pathlib import Path
import re
import select
import sqlite3
import subprocess
import sys
import tempfile
import time

cli = sys.argv[1]
root = Path(os.environ['HOME'])
queue = root / 'state/orchestrator'
jobs_tls.Connection.directory = queue / 'tls'
with (root / 'jobs.toml').open('a') as config:
    config.write("\nlisten=['127.0.0.1:0']\n")
token = subprocess.check_output([cli, 'jobs', 'token'], timeout=10).decode().strip().split('.')[1]
data = b'fixture for replay'
digest = hashlib.sha256(data).hexdigest()
chunk = json.dumps(dict(sha256=digest, offset=0, last=True,
                        bytes=base64.b64encode(data).decode()))
headers = {'Authorization': 'Bearer ' + token, 'Content-Type': 'application/json'}


def until(condition, timeout=15):
    end = time.monotonic() + timeout
    while not condition():
        assert time.monotonic() < end, 'fixture failed to reach checkpoint'
        time.sleep(.01)


def wait_for_jobs(proc):
    def ready():
        assert proc.poll() is None, (root / 'server.log').read_text()
        match = re.search(r'jobs: listening on 127.0.0.1:(\d+)', (root / 'server.log').read_text())
        if match:
            addr = ('127.0.0.1', int(match[1]))
            with contextlib.closing(jobs_tls.Connection(*addr, timeout=3)) as conn:
                conn.request('GET', '/v1/jobs', headers=headers)
                if conn.getresponse().status == 200:
                    proc.addr = addr
                    return True
    until(ready)


@contextlib.contextmanager
def server(wait=True, **env):
    with tempfile.TemporaryDirectory(dir=root) as home, (root / 'server.log').open('w') as log:
        proc = subprocess.Popen([cli, 'serve', '--listen', '127.0.0.1:0',
                                 '--no-scan', '--no-pull', '--no-poll'],
                                env=dict(os.environ, HOME=home, **env), stderr=log)
        try:
            if wait:
                wait_for_jobs(proc)
            yield proc
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    assert proc.wait(timeout=8) == 0
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    raise


def upload(proc):
    conn = jobs_tls.Connection(*proc.addr, timeout=5)
    conn.request('PUT', '/v1/jobs/artifact', chunk, headers)
    return conn


def alive(pid):
    try:
        return Path(f'/proc/{pid}/stat').read_text().split(') ')[1][0] not in 'ZX'
    except FileNotFoundError:
        return False


def queue_startup(case):
    subprocess.check_call([cli, 'jobs', 'list'], timeout=10, stdout=subprocess.DEVNULL)
    log = (root / 'server.log').read_text

    def check_usage():
        until(lambda: 'usage.db on ' in log())
        port = int(re.search(r'usage.db on 127.0.0.1:(\d+)', log())[1])
        with contextlib.closing(http.client.HTTPConnection('127.0.0.1', port, timeout=3)) as conn:
            conn.request('GET', '/v1/status')
            assert conn.getresponse().status == 200
        assert 'jobs: listening on' not in log()

    with contextlib.closing(sqlite3.connect(queue / 'jobs.db')) as db:
        if case == 'second-open':
            # Each handle allocates one request generation. Fail only the second.
            generation, = db.execute('SELECT generation FROM queue').fetchone()
            db.execute(f"""CREATE TRIGGER fail_open BEFORE UPDATE OF generation ON queue
                           WHEN NEW.generation = {generation + 2}
                           BEGIN SELECT RAISE(ABORT, 'second open failed'); END""")
            with server(wait=False):
                until(lambda: 'second open failed' in log())
                check_usage()
            assert 'jobs: listening on' not in log()
            assert log().count('scheduler disabled') == 1
            return

        db.execute('BEGIN IMMEDIATE')

        def blocked():
            until(lambda: 'tracti jobs:' in log())
            check_usage()
            assert 'retrying' in log(), log()

        # Shutdown while the writer is still holding the queue.
        with server(wait=False):
            blocked()
            started = time.monotonic()
        assert time.monotonic() - started < 3.2
        assert db.in_transaction and 'jobs: listening on' not in log()

        with server(wait=False) as proc:
            blocked()
            db.rollback()
            wait_for_jobs(proc)
            until((queue / 'wake.sock').exists)
            assert 'scheduler disabled' not in log()
            assert log().count('retrying') == 1


def register(proc):
    url = f'https://127.0.0.1:{proc.addr[1]}'
    registration = subprocess.check_output([cli, 'jobs', 'token'], timeout=5)
    subprocess.run([cli, 'jobs', 'remote', 'add', url], input=registration, check=True, timeout=5)
    return [cli, 'jobs', '--remote', url]


def scheduler_failure():
    log = (root / 'server.log').read_text
    with server() as proc, contextlib.closing(sqlite3.connect(queue / 'jobs.db')) as db:
        def request(method, suffix, body=None, expected=200):
            with contextlib.closing(jobs_tls.Connection(*proc.addr, timeout=3)) as conn:
                conn.request(method, '/v1/jobs' + suffix, json.dumps(body), headers)
                reply = conn.getresponse()
                result = json.load(reply)
                assert reply.status == expected, (suffix, reply.status, expected)
                return result

        # Retain a completed job with outputs, then queue one on a drained node.
        remote = register(proc)
        (root / 'fault').write_text('exit:0')
        subprocess.check_call(remote + ['nodes', 'add', 'local'], timeout=5)
        subprocess.check_call(remote + ['submit', '-f', 'image.yaml'], timeout=5)
        until(lambda: request('GET', '/1')['job']['state'] == 'succeeded')
        (root / 'state/outputs/1/result').write_text('finished')
        subprocess.check_call(remote + ['drain', 'local'], timeout=5)

        job = json.loads(subprocess.check_output(
            [cli, 'jobs', 'submit', '-f', 'image.yaml', '--key', 'first', '--json']))
        key = '/' + str(job['id'])
        until(lambda: request('GET', key)['job']['pending'] != 'awaiting_tick')
        replay = dict(spec=job['resolved']['spec'], context=job['context'], idempotency_key='first')
        fresh = dict(replay, idempotency_key='second')

        # Only scheduling reads the project cursors. Queue reads and writes
        # must still work while the scheduler repeatedly backs off.
        with db:
            db.execute("UPDATE queue SET cursors='null'")
        until(lambda: log().count('scheduler tick failed') >= 2)
        for suffix in ('', '/preflight'):
            error = request('POST', suffix, fresh, 503)
            assert error['kind'] == 'unavailable' and 'scheduler' in error['message']
            assert request('POST', suffix, replay)['id'] == job['id']
        assert len(request('GET', '')) == 2
        subprocess.check_call(remote + ['fetch', '1', '--to', 'retained'], timeout=5)
        assert Path('retained/result').read_text() == 'finished'
        assert request('POST', key + '/cancel')['state'] == 'cancelled'
        assert request('GET', key)['job']['state'] == 'cancelled'
        port = int(re.search(r'usage.db on 127.0.0.1:(\d+)', log())[1])
        with contextlib.closing(http.client.HTTPConnection('127.0.0.1', port, timeout=3)) as conn:
            conn.request('GET', '/v1/status')
            assert conn.getresponse().status == 200
        with db:
            db.execute("UPDATE queue SET cursors='{}'")
        def recovered():
            with contextlib.closing(jobs_tls.Connection(*proc.addr, timeout=3)) as conn:
                conn.request('POST', '/v1/jobs/preflight', json.dumps(fresh), headers)
                return conn.getresponse().status == 200
        until(recovered)
        assert request('POST', '', fresh)['id'] != job['id']


def monitor(timeout):
    with contextlib.ExitStack() as children:
        def watch(*args):
            proc = subprocess.Popen(remote + list(args), stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            children.enter_context(proc)
            children.callback(proc.kill)
            return proc

        with server() as proc:
            remote = register(proc)
            if not timeout:
                subprocess.check_output(remote + ['nodes', 'add', 'local'], timeout=5)
                subprocess.check_output(remote + ['submit', '-f', 'image.yaml'], timeout=5)
                until(lambda: (root / 'starts').exists() and (root / 'starts').read_text())
                path = root / ((root / 'starts').read_text().strip() + '.log')
                path.write_bytes(b'first line\n')
                wait = watch('wait', '1', '--json')
                logs = watch('logs', '1', '--follow')
                assert select.select([logs.stdout], [], [], 8)[0]
                assert logs.stdout.readline() == b'first line\n'
                time.sleep(.35)
                assert wait.poll() is None
        if timeout:
            wait = watch('wait', '1', '--json')
            logs = watch('logs', '1', '--follow')
            for child in (wait, logs):
                out, err = child.communicate(timeout=15)
                assert child.returncode == 75, (child.returncode, err)
                assert not out and b'monitoring ended' in err and b'job may still be running' in err
            return

        # Stay down long enough to lose both immediate HTTP attempts.
        time.sleep(.7)
        assert wait.poll() is None and logs.poll() is None, (wait.poll(), logs.poll())
        path.write_bytes(b'first line\nlast line\n')
        config = root / 'jobs.toml'
        config.write_text(config.read_text().replace('127.0.0.1:0', '%s:%d' % proc.addr))
        with server():
            subprocess.check_output(remote + ['cancel', '1'], timeout=5)
            result, err = wait.communicate(timeout=12)
            assert wait.returncode == 130 and json.loads(result)['job']['state'] == 'cancelled', err
            rest, err = logs.communicate(timeout=12)
            assert logs.returncode == 0 and rest == b'last line\n', (rest, err)


def late_magicdns(stall):
    fake = root / 'tailscale'
    fake.write_text("""#!/bin/sh
cd "${0%/*}" || exit 1
[ "$*" = 'status --json' ] || exit 1
if [ ! -f ready ]; then
    printf '{"BackendState":"%s","Self":{"DNSName":"cached.ours.ts.net."}}\n' "$INITIAL_STATE"
    exit 0
fi
echo $$ >> retries
if [ -f stall ]; then
    sleep 15 &
    echo "$$ $!" > pids
    wait
fi
echo '{"BackendState":"Running","Self":{"DNSName":"queue.ours.ts.net."}}'
""")
    fake.chmod(0o700)
    initial = 'NeedsLogin' if stall else 'Stopped'
    with server(TRACTI_TAILSCALE=str(fake), INITIAL_STATE=initial) as proc:
        request_headers = headers.copy()

        def status(host):
            with contextlib.closing(jobs_tls.Connection(*proc.addr, timeout=3)) as conn:
                conn.request('HEAD', '/v1/jobs', headers=dict(request_headers, Host=host))
                return conn.getresponse().status

        assert status('queue.ours.ts.net') == status('queue.other.ts.net') == 403
        assert [status(host) for host in ('cached', 'cached.ours.ts.net')] == [403, 403], initial
        if stall:
            (root / 'stall').touch()
        (root / 'ready').touch()
        # Allow the production 30 s retry interval. Repeated requests alone
        # must never start a lookup, even for the right label.
        for _ in range(5):
            assert status('queue.ours.ts.net') == status('queue.other.ts.net') == 403
        assert not (root / 'retries').exists()
        until((root / 'retries').exists, 36)
        if not stall:
            until(lambda: status('Queue.Ours.ts.net:7878') == 200)
            assert status('QUEUE:7879') == 200
            for host in ('cached', 'cached.ours.ts.net', 'queue.other.ts.net', 'queueing',
                         'myqueue', 'queue..ts.net', 'queue.', 'queue.ours.ts.net.'):
                assert status(host) == 403, host
            assert len((root / 'retries').read_text().splitlines()) == 1
            return
        until(lambda: (root / 'pids').exists() and (root / 'pids').read_text())
        pids = list(map(int, (root / 'pids').read_text().split()))
        assert len(pids) == 2 and all(map(alive, pids))
        # The credential refresher must keep running during the stalled read.
        rotated = subprocess.check_output([cli, 'jobs', 'token', '--rotate'], timeout=2)
        request_headers['Authorization'] = 'Bearer ' + rotated.decode().strip().split('.')[1]
        until(lambda: status('localhost') == 200, 1)
        assert status('queue.other.ts.net') == 403
        assert all(map(alive, pids))
        started = time.monotonic()
    elapsed = time.monotonic() - started
    assert elapsed < 3.2, elapsed
    assert not any(map(alive, pids)), 'status group survived serve'


if len(sys.argv) > 2:
    if sys.argv[2] in ('monitor', 'monitor-timeout'):
        monitor(sys.argv[2] == 'monitor-timeout')
    elif sys.argv[2] == 'tick-failure':
        scheduler_failure()
    elif sys.argv[2] in ('second-open', 'busy-start'):
        queue_startup(sys.argv[2])
    else:
        late_magicdns(sys.argv[2] == 'stall')
    sys.exit(0)


# The fake has committed the effect of start but hasn't returned to the
# local agent. The exchange then enters a synchronous lease check.
docker = root / 'docker'
docker.write_text(docker.read_text().replace("if mode == 'hang-start' and op == 'start':", """
        if op == 'start':
            (root / 'pids').write_text(f'{os.getppid()} {os.getpid()}')
            time.sleep(45)
        if mode == 'hang-start' and op == 'start':"""))
spool = queue / 'snapshots'
with (root / 'gate').open('w') as gate, contextlib.closing(sqlite3.connect(queue / 'jobs.db')) as db:
    fcntl.flock(gate, fcntl.LOCK_EX)
    with server(TRACTI_TEST_JOBS_PAUSES=str(root)) as proc:
        until(lambda: (root / 'pids').exists() and (root / 'pids').read_text())
        agent, fake = map(int, (root / 'pids').read_text().split())
        assert os.getpgid(fake) == agent == os.getpgid(agent)
        os.link(gate.name, root / 'lease')
        until((root / 'lease.ready').exists)
        os.link(gate.name, root / 'upload')
        pending = upload(proc)
        until((root / 'upload.ready').exists)
        assert (spool / (digest + '.part')).read_bytes() == data
        db.execute('BEGIN IMMEDIATE')
        assert alive(agent) and alive(fake)
    pending.close()
    assert db.in_transaction and proc.returncode == 0
    assert not alive(agent) and not alive(fake), 'agent group outlived server'
    db.rollback()

# Fresh server, same state. Inspect must adopt the running attempt once.
# The sender never saw an acknowledgement, so replay the full last chunk.
with server() as proc:
    def running():
        with contextlib.closing(jobs_tls.Connection(*proc.addr, timeout=5)) as conn:
            conn.request('GET', '/v1/jobs/1', headers=headers)
            detail = json.load(conn.getresponse())
            assert len(detail['attempts']) == 1
            return detail['job']['state'] == 'running'
    until(running)
    assert len((root / 'starts').read_text().splitlines()) == 1
    for _ in range(2):
        with contextlib.closing(upload(proc)) as conn:
            assert conn.getresponse().status == 200
        assert (spool / digest).read_bytes() == data
        assert not (spool / (digest + '.part')).exists()
