INSERT INTO tool_packages (name,revision,description,input_schema,requirements,idle_since,archive)
VALUES ('f034','r034','demo','{}','{}',42,X'42');
INSERT INTO tool_pins VALUES ('canvas-034','agent-034','r034');
INSERT INTO tool_local_uses VALUES ('r034',7);
INSERT INTO tool_pin_notices(id,canvas,agent,body,created_at) VALUES('notice-034','canvas-034','agent-034','[Tool loadout] Pinned `f034`',42);
INSERT INTO tool_applied_notices VALUES ('notice-034');
-- expect
SELECT archive=X'42' AND idle_since=42 FROM tool_packages WHERE revision='r034';
SELECT count(*)=1 FROM tool_pins WHERE canvas='canvas-034' AND revision='r034';
SELECT successes=7 FROM tool_local_uses WHERE revision='r034';
SELECT COUNT(*)=1 FROM tool_pin_notices WHERE id='notice-034';
SELECT COUNT(*)=1 FROM tool_applied_notices WHERE id='notice-034';
