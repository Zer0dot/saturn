INSERT INTO authorization_global(user_id,revision) VALUES ('f001-u',9);
INSERT INTO authorization_conversation(user_id,conversation_id,task_id) VALUES ('f001-u','f001-a','task-046');
INSERT INTO authorization_history(user_id,conversation_id,task_id,source,kind,text) VALUES ('f001-u','f001-a','task-046','f045-m','restriction','Local only');
-- expect
SELECT COUNT(*) = 1 FROM authorization_global WHERE user_id='f001-u' AND revision=9 AND prefilter=0;
SELECT COUNT(*) = 1 FROM authorization_conversation JOIN authorization_history USING(user_id,conversation_id,task_id) WHERE source='f045-m' AND kind='restriction' AND text='Local only';
