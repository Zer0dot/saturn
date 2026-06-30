-- Batched ask_user: one ask_user call with N questions becomes ONE callback the
-- user answers all at once, instead of N separate callbacks. `sub_questions`
-- holds a JSON array of `{"question": "...", "options": [...]}` objects when a
-- batch carries 2+ questions. Single-question asks keep the existing scalar
-- `question`/`options` columns and leave `sub_questions` NULL (backward compat:
-- old rows and single-question new rows render through the unchanged path).
ALTER TABLE callbacks ADD COLUMN sub_questions TEXT;
