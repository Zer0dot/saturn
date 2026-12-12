INSERT INTO messages (id,to_agent,msg_type,payload,created_at,sender_kind)
VALUES ('message-041','reply-040','system','Fixture fire',0,'system');
INSERT INTO communication_reply_events (message_id,watcher_id,credential_digest,operation,destination,update_id,sent_at,text)
SELECT 'message-041','watcher-041',credential_digest,'fixture.reply.v1','dm:123','update:456',sent_at,text FROM communication_reply_events WHERE message_id='message-040';
-- expect
SELECT EXISTS(SELECT 1 FROM communication_reply_events WHERE message_id='message-041' AND operation='fixture.reply.v1' AND destination='dm:123' AND update_id='update:456' AND consumed=0);
