INSERT INTO agents (id,title,model,last_activity,created_at) VALUES ('reply-040','Reply','test',0,0);
INSERT INTO messages (id,to_agent,msg_type,payload,created_at,sender_kind)
VALUES ('message-040','reply-040','system','Telegram fire',0,'system');
INSERT INTO telegram_reply_events (message_id,watcher_id,credential_digest,chat_id,update_id,sent_at,text)
VALUES ('message-040','watcher-040',zeroblob(32),12,345,1800000000,'hello');
-- expect
SELECT EXISTS(SELECT 1 FROM communication_reply_events WHERE message_id='message-040' AND watcher_id='watcher-040' AND operation='telegram.sendMessage.v1' AND destination='12' AND update_id='345' AND sent_at=1800000000 AND text='hello' AND consumed=1);
