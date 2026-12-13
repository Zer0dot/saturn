INSERT INTO scenes (scene_id,agent_id,title,revision,source,placement,height,status,resources,position)
VALUES ('scene-043','reply-040','Map',2,'map()','right',512,'minimized','["osm"]',500);
-- expect
SELECT EXISTS(SELECT 1 FROM scenes WHERE scene_id='scene-043' AND placement='right' AND height=512 AND status='minimized' AND resources='["osm"]' AND position=500);
