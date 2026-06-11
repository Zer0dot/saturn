-- Resolution metadata for callbacks: when a callback left 'pending' and (on
-- failure) why. Lets GET /agents/{id}/asked-questions + GET /callbacks/asked
-- reconstruct "answered/failed Ns ago" + the failure reason on refresh, rather
-- than relying on the forward-only SSE stream. Additive + nullable so existing
-- rows are untouched.
ALTER TABLE callbacks ADD COLUMN resolved_at INTEGER; -- unix secs; set when status leaves 'pending'
ALTER TABLE callbacks ADD COLUMN fail_reason TEXT;    -- wire reason string; set on fail only
