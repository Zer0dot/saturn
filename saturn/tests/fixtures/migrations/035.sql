INSERT INTO approval_decisions (id,agent_id,tool,summary,decision,reason,source,created_at)
VALUES ('d035','agent-035','bash','sudo ls','block','denied by rule','rule',42);
INSERT INTO approval_script_hashes (command,path,sha256,approved_at)
VALUES ('sh poll.sh','/ws/poll.sh','abc',42);
-- expect
SELECT decision='block' AND source='rule' AND created_at=42 FROM approval_decisions WHERE id='d035';
SELECT sha256='abc' FROM approval_script_hashes WHERE path='/ws/poll.sh';
SELECT COUNT(*)=0 FROM approval_launch_pins;
