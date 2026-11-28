INSERT INTO approval_decisions
    (id,agent_id,tool,summary,decision,reason,source,stage,jev_p,created_at)
VALUES ('d036','agent-036','bash','rm -rf x','block','risky','classifier','jev',0.83,42);
-- expect
SELECT stage='jev' AND jev_p=0.83 FROM approval_decisions WHERE id='d036';
SELECT stage IS NULL AND jev_p IS NULL FROM approval_decisions WHERE id='d035';
