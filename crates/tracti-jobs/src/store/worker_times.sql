-- One entry per exchange that supplied start or exit evidence. Keep it
-- with the accounting event, independent of attempts and their retention.
CREATE TABLE worker_times (
    seq INTEGER PRIMARY KEY REFERENCES job_accounting(seq),
    worker_started INTEGER, worker_finished INTEGER,
    worker_now INTEGER, received INTEGER NOT NULL
);

-- Earlier versions kept the unadjusted values in job_accounting. Leave
-- that evidence intact. Bound retained attempts as for a v1 reply without
-- a sample. A version-8 backfill joins the final attempt onto every event,
-- so a dispatch event alone does not establish when a start was observed.
UPDATE attempts AS a
SET started = max(dispatched, min(started, coalesce((
        SELECT at FROM events WHERE job=a.job AND attempt=a.number
          AND state IN ('"running"','"succeeded"','"failed"','"cancelled"','"manually_lost"','"forced_lost"')
        ORDER BY seq LIMIT 1), dispatched))),
    finished = max(dispatched, min(
        max(finished, dispatched + max(0, coalesce(finished - started, 0))), coalesce((
        SELECT at FROM events WHERE job=a.job AND attempt=a.number
        ORDER BY seq DESC LIMIT 1), dispatched)))
WHERE started IS NOT NULL OR finished IS NOT NULL;
