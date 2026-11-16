-- Rows at schema 024; each expect query must return 1 at head.
INSERT INTO rtk_observations (id, filter, input_bytes, output_bytes, created_at) VALUES ('f024-o', 'git-diff', 100, 10, 1);
-- expect
SELECT COUNT(*) = 1 FROM rtk_canvas WHERE singleton = 1 AND length(canvas_id) = 32;
SELECT filter = 'git-diff' AND output_bytes = 10 FROM rtk_observations WHERE id = 'f024-o';
