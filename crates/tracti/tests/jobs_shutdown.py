"""Keep the lease check, SQLite writer and upload blocked through server exit."""
import base64
import contextlib
import fcntl
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import tempfile
import time

cli = sys.argv[1]
root = Path(os.environ['HOME'])
queue = root / 'state/orchestrator'
token = subprocess.check_output([cli, 'jobs', 'token'], timeout=10).decode().strip()
data = b'fixture for replay'
digest = hashlib.sha256(data).hexdigest()
chunk = json.dumps(dict(sha256=digest, offset=0, last=True,
                        bytes=base64.b64encode(data).decode()))
headers = {'Authorization': 'Bearer ' + token, 'Content-Type': 'application/json'}


def until(condition):
    end = time.monotonic() + 15
    while not condition():
        assert time.monotonic() < end, 'fixture failed to reach checkpoint'
        time.sleep(.01)


@contextlib.contextmanager
def server(**env):
    with tempfile.TemporaryDirectory(dir=root) as home, (root / 'server.log').open('w') as log:
        proc = subprocess.Popen([cli, 'serve', '--listen', '127.0.0.1:0',
                                 '--no-scan', '--no-pull', '--no-poll'],
                                env=dict(os.environ, HOME=home, **env), stderr=log)
        try:
            def ready():
                assert proc.poll() is None, (root / 'server.log').read_text()
                match = re.search(r'on 127.0.0.1:(\d+)', (root / 'server.log').read_text())
                if match:
                    addr = ('127.0.0.1', int(match[1]))
                    with contextlib.closing(http.client.HTTPConnection(*addr, timeout=3)) as conn:
                        conn.request('GET', '/v1/jobs', headers=headers)
                        if conn.getresponse().status == 200:
                            proc.addr = addr
                            return True
            until(ready)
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
    conn = http.client.HTTPConnection(*proc.addr, timeout=5)
    conn.request('PUT', '/v1/jobs/artifact', chunk, headers)
    return conn


def alive(pid):
    try:
        return Path(f'/proc/{pid}/stat').read_text().split(') ')[1][0] not in 'ZX'
    except FileNotFoundError:
        return False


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
        with contextlib.closing(http.client.HTTPConnection(*proc.addr, timeout=5)) as conn:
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
