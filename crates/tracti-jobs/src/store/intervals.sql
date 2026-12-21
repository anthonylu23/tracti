-- Normalize the unreleased drafts once. An older event without a sample
-- uses its own timestamp as the receipt. A dispatch carrying endpoints
-- copied from an attempt by the original backfill proves only dispatch.
CREATE TEMP TABLE intervals AS
WITH first AS (
    SELECT job, number, dispatched,
           min(seq) FILTER (WHERE started IS NOT NULL) AS first_start,
           min(seq) FILTER (WHERE finished IS NOT NULL) AS first_end
    FROM job_accounting WHERE number IS NOT NULL GROUP BY job, number
), readings AS (
    SELECT h.seq, h.dispatched,
           coalesce(w.worker_started, h.started) AS start,
           coalesce(w.worker_finished, h.finished) AS finish,
           coalesce(w.received - w.worker_now, 0) AS shift,
           CASE WHEN h.state = '"dispatching"' THEN h.dispatched
                ELSE coalesce(w.received, h.at) END AS receipt
    FROM job_accounting h LEFT JOIN worker_times w USING (seq)
), bounds AS (
    SELECT f.job, f.number, f.dispatched,
           max(f.dispatched, min(s.start + s.shift, s.receipt)) AS started,
           min(e.finish + e.shift, e.receipt) AS finished
    FROM first f LEFT JOIN readings s ON s.seq=f.first_start
                 LEFT JOIN readings e ON e.seq=f.first_end
)
SELECT job, number, started, max(coalesce(started, dispatched), finished) AS finished
FROM bounds;

CREATE UNIQUE INDEX temp.by_attempt ON intervals(job,number);
UPDATE attempts AS a SET started=i.started, finished=i.finished
FROM intervals i WHERE a.job=i.job AND a.number=i.number;
UPDATE job_accounting AS a
SET started=CASE WHEN a.started IS NOT NULL THEN i.started END,
    finished=CASE WHEN a.finished IS NOT NULL THEN i.finished END
FROM intervals i WHERE a.job=i.job AND a.number=i.number;
DROP TABLE temp.intervals;
