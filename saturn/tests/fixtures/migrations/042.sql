INSERT INTO scenes VALUES ('scene-042','reply-040','Clock',1,'tick()');
INSERT INTO scene_actions VALUES ('request-042','scene-042',1,'message-042');
-- expect
SELECT EXISTS(SELECT 1 FROM scenes JOIN scene_actions USING(scene_id,revision) WHERE agent_id='reply-040' AND source='tick()' AND request_id='request-042');
