-- Rows at schema 029; each expect query must return 1 at head.
INSERT INTO agents (id, title, last_activity, created_at) VALUES ('f029-target', 'F029 Target', 1, 1);
INSERT INTO agents (id, title, last_activity, created_at, ephemeral_parent_id) VALUES ('f029-fork', 'F029 Target', 1, 1, 'f029-target');
INSERT INTO callbacks (id, sender_kind, sender_id, to_agent, status, created_at) VALUES ('f029-ex', 'agent', 'f029-target', 'f029-fork', 'pending', 1);
INSERT INTO ask_exchanges (exchange_id, target_id, latest_fork_id) VALUES ('f029-ex', 'f029-target', 'f029-fork');
INSERT INTO ask_rounds (fork_id, exchange_id, callback_id, round, request_id, request_body) VALUES ('f029-fork', 'f029-ex', 'f029-ex', 1, 'r1', 'what?');
-- expect
SELECT latest_fork_id = 'f029-fork' AND promoted_agent_id IS NULL FROM ask_exchanges WHERE exchange_id = 'f029-ex';
SELECT round = 1 AND request_body = 'what?' FROM ask_rounds WHERE fork_id = 'f029-fork';
