CREATE TABLE queue (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    controller TEXT NOT NULL, cursors TEXT NOT NULL DEFAULT '{}',
    generation INTEGER NOT NULL DEFAULT 0, enrollment INTEGER NOT NULL DEFAULT 0
);

-- Keep the job id and submitter/key after removal. A worker may still
-- have the id fenced in its journal.
CREATE TABLE jobs (
    id INTEGER PRIMARY KEY, submitter TEXT NOT NULL, idem TEXT NOT NULL,
    resolved TEXT NOT NULL, context TEXT NOT NULL, submitted INTEGER NOT NULL,
    state TEXT NOT NULL, pending TEXT NOT NULL, bypasses INTEGER NOT NULL,
    removed INTEGER NOT NULL DEFAULT 0, collection TEXT NOT NULL DEFAULT '"retained"',
    remove_requested INTEGER NOT NULL DEFAULT 0, resolve_number INTEGER,
    UNIQUE(submitter, idem)
);
CREATE INDEX job_keys ON jobs(idem);

CREATE TABLE attempts (
    job INTEGER NOT NULL REFERENCES jobs(id), number INTEGER NOT NULL,
    node TEXT NOT NULL, worker_id TEXT NOT NULL,
    reservation TEXT NOT NULL, state TEXT NOT NULL, dispatched INTEGER NOT NULL,
    started INTEGER, code INTEGER, oom INTEGER, finished INTEGER,
    refusal TEXT NOT NULL, fence_pending INTEGER NOT NULL,
    oom_evidence TEXT NOT NULL DEFAULT '"unknown"',
    PRIMARY KEY(job,number)
);

-- The sender or cancellation consumes this proof of non-delivery.
CREATE TABLE unsent (job INTEGER PRIMARY KEY REFERENCES jobs(id), number INTEGER NOT NULL);

CREATE TABLE events (
    seq INTEGER PRIMARY KEY, job INTEGER NOT NULL REFERENCES jobs(id),
    at INTEGER NOT NULL, state TEXT NOT NULL, attempt INTEGER,
    reason TEXT NOT NULL, loss_evidence TEXT
);
CREATE INDEX history ON events(job, seq);

CREATE TABLE nodes (
    name TEXT PRIMARY KEY, worker_id TEXT NOT NULL UNIQUE, ssh TEXT NOT NULL,
    command TEXT, draining INTEGER NOT NULL, contact INTEGER, blocked TEXT NOT NULL,
    generation INTEGER NOT NULL DEFAULT 0, capacity TEXT
);

-- Only the data needed for aggregation survives removal.
CREATE TABLE job_accounting (
    seq INTEGER PRIMARY KEY, job INTEGER NOT NULL, at INTEGER NOT NULL,
    project TEXT NOT NULL, priority TEXT NOT NULL, submitted INTEGER NOT NULL,
    state TEXT NOT NULL, number INTEGER, node TEXT,
    cpus INTEGER, memory TEXT, gpus INTEGER,
    dispatched INTEGER, started INTEGER, finished INTEGER, attempt_state TEXT
);
CREATE INDEX accounting_history ON job_accounting(job,seq);

-- Use the raw decimal JSON token for unsigned bytes, even above i64::MAX.
CREATE VIEW accounting_event AS
SELECT e.seq, e.job, e.at,
       coalesce(json_extract(j.resolved,'$.spec.project'), json_extract(j.context,'$.project')) AS project,
       json_extract(j.resolved,'$.spec.priority') AS priority,
       j.submitted, e.state, e.attempt AS number, a.node,
       json_extract(a.reservation,'$.cpus') AS cpus,
       a.reservation -> 'memory' AS memory,
       json_array_length(a.reservation,'$.devices') AS gpus,
       a.dispatched, a.started, a.finished, a.state AS attempt_state
FROM events e JOIN jobs j ON j.id=e.job
LEFT JOIN attempts a ON a.job=e.job AND a.number=e.attempt
WHERE j.removed=0;

CREATE TRIGGER append_accounting AFTER INSERT ON events BEGIN
    INSERT INTO job_accounting SELECT * FROM accounting_event WHERE seq=NEW.seq;
END;

-- One entry per exchange that supplied start or exit evidence. Keep it
-- with the accounting event, independent of attempts and their retention.
CREATE TABLE worker_times (
    seq INTEGER PRIMARY KEY REFERENCES job_accounting(seq),
    worker_started INTEGER, worker_finished INTEGER,
    worker_now INTEGER, received INTEGER NOT NULL
);
