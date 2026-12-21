-- Only the data needed for aggregation survives removal. The sequence
-- belongs to the queue event, so backfill and live writes share one key.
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

INSERT INTO job_accounting SELECT * FROM accounting_event;
CREATE TRIGGER append_accounting AFTER INSERT ON events BEGIN
    INSERT INTO job_accounting SELECT * FROM accounting_event WHERE seq=NEW.seq;
END;
