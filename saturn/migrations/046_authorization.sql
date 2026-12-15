BEGIN;
CREATE TABLE authorization_global (
    user_id TEXT PRIMARY KEY NOT NULL,
    revision INTEGER NOT NULL DEFAULT 0,
    ingress INTEGER NOT NULL DEFAULT 0,
    prefilter INTEGER NOT NULL DEFAULT 0,
    blocked INTEGER NOT NULL DEFAULT 0,
    context TEXT NOT NULL DEFAULT '{"grants":[],"restrictions":[]}'
);
CREATE TABLE authorization_conversation (
    user_id TEXT NOT NULL REFERENCES authorization_global(user_id) ON DELETE CASCADE,
    conversation_id TEXT NOT NULL,
    task_id TEXT NOT NULL UNIQUE,
    blocked INTEGER NOT NULL DEFAULT 0,
    context TEXT NOT NULL DEFAULT '{"grants":[],"restrictions":[]}',
    PRIMARY KEY(user_id, conversation_id)
);
CREATE TABLE authorization_history (
    id INTEGER PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES authorization_global(user_id) ON DELETE CASCADE,
    conversation_id TEXT,
    task_id TEXT,
    source TEXT NOT NULL,
    kind TEXT NOT NULL,
    text TEXT NOT NULL
);
CREATE INDEX authorization_history_user ON authorization_history(user_id, id);
-- Root message ids survive delegation before the scout has picked a task.
CREATE TABLE authorization_inputs (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    message TEXT NOT NULL UNIQUE,
    user_id TEXT NOT NULL,
    conversation TEXT NOT NULL,
    reply_to TEXT,
    auto INTEGER,
    task TEXT
);
CREATE INDEX authorization_pending ON authorization_inputs(user_id,seq) WHERE task IS NULL;
-- Invalidate stale Settings drafts without starving the scout on later arrivals.
CREATE TRIGGER authorization_ingress AFTER INSERT ON authorization_inputs
WHEN NEW.task IS NULL
BEGIN
    UPDATE authorization_inputs SET auto=(SELECT value!='off' FROM settings
        WHERE key='tool_approval_mode') WHERE seq=NEW.seq;
    INSERT INTO authorization_global(user_id,ingress) VALUES(NEW.user_id,1)
        ON CONFLICT(user_id) DO UPDATE SET ingress=ingress+1;
END;
CREATE TRIGGER authorization_off AFTER INSERT ON settings
WHEN NEW.key='tool_approval_mode' AND NEW.value='off'
BEGIN
    UPDATE authorization_inputs SET auto=0 WHERE task IS NULL;
END;
CREATE TABLE authorization_turns (agent TEXT PRIMARY KEY NOT NULL, origin TEXT NOT NULL);
CREATE TABLE authorization_links (message TEXT PRIMARY KEY NOT NULL, origin TEXT NOT NULL);
CREATE TABLE authorization_callbacks (callback TEXT PRIMARY KEY NOT NULL, origin TEXT NOT NULL);

CREATE TRIGGER authorization_question AFTER INSERT ON callbacks
WHEN NEW.sender_kind='agent'
BEGIN
    INSERT INTO authorization_callbacks SELECT NEW.id,origin FROM authorization_turns WHERE agent=NEW.sender_id;
END;

CREATE TRIGGER authorization_human AFTER INSERT ON messages
WHEN NEW.sender_kind='user' AND NEW.sender_id IS NOT NULL AND NEW.processed=0
BEGIN
    INSERT INTO authorization_inputs(message,user_id,conversation)
    SELECT NEW.id,NEW.sender_id,NEW.to_agent
    WHERE NEW.msg_type='standard' OR (NEW.msg_type='callback_request' AND EXISTS (
        SELECT 1 FROM callbacks WHERE id=NEW.callback_id AND sender_kind='user'
          AND sender_id=NEW.sender_id AND to_agent=NEW.to_agent AND question IS NOT NULL
          AND purpose IS NULL AND skill_name IS NULL));
    INSERT INTO authorization_inputs(message,user_id,conversation,reply_to)
    SELECT NEW.id,NEW.sender_id,COALESCE(i.conversation,NEW.to_agent),a.origin
    FROM callbacks c LEFT JOIN authorization_callbacks a ON a.callback=c.id
    LEFT JOIN authorization_inputs i ON i.message=a.origin
    WHERE NEW.msg_type='callback_response' AND c.id=NEW.callback_id AND c.sender_kind='agent'
      AND c.sender_id=NEW.to_agent AND c.to_agent IS NULL AND c.purpose IS NULL
      AND c.status='fulfilled' AND c.response_payload IS NOT NULL
      AND (c.question IS NOT NULL OR c.sub_questions IS NOT NULL)
      AND (a.origin IS NULL OR i.user_id=NEW.sender_id);
END;

CREATE TRIGGER authorization_scene AFTER INSERT ON scene_actions
BEGIN
    DELETE FROM authorization_inputs WHERE message=NEW.message_id;
END;

CREATE TRIGGER authorization_delegation AFTER INSERT ON messages
WHEN NEW.sender_kind='agent'
BEGIN
    INSERT INTO authorization_links SELECT NEW.id,origin FROM authorization_turns
    WHERE agent=NEW.sender_id AND NEW.msg_type IN ('standard','callback_request','workstream_invite');
    INSERT INTO authorization_links SELECT NEW.id,a.origin FROM authorization_callbacks a
    JOIN callbacks c ON c.id=a.callback WHERE a.callback=NEW.callback_id
      AND c.sender_id=NEW.to_agent AND c.to_agent=NEW.sender_id AND NEW.msg_type='callback_response';
END;

CREATE TRIGGER authorization_cancel AFTER DELETE ON messages
WHEN OLD.processed=0 AND EXISTS (SELECT 1 FROM authorization_inputs WHERE message=OLD.id)
BEGIN
    UPDATE authorization_global SET blocked=1,revision=revision+1 WHERE user_id=OLD.sender_id;
    -- Reviewing only the standing context cannot restore a canceled task grant.
    UPDATE authorization_conversation SET blocked=1, context=json_set(context,'$.grants',json_array())
        WHERE user_id=OLD.sender_id AND conversation_id=(
            SELECT conversation FROM authorization_inputs WHERE message=OLD.id);
    DELETE FROM authorization_inputs WHERE message=OLD.id;
END;

-- Stop and termination share the same atomic invalidation, including in-flight work.
CREATE VIEW authorization_roots AS
    SELECT user_id,conversation_id FROM authorization_conversation
    UNION SELECT user_id,conversation FROM authorization_inputs WHERE task IS NULL;
CREATE TRIGGER authorization_retire INSTEAD OF DELETE ON authorization_roots
BEGIN
    INSERT INTO authorization_history(user_id,conversation_id,task_id,source,kind,text)
        SELECT user_id,conversation_id,task_id,'stop','retire',context
        FROM authorization_conversation
        WHERE user_id=OLD.user_id AND conversation_id=OLD.conversation_id;
    UPDATE authorization_conversation SET task_id=lower(hex(randomblob(16))),
        context=json_set(context,'$.grants',json_array())
        WHERE user_id=OLD.user_id AND conversation_id=OLD.conversation_id;
    INSERT INTO authorization_global(user_id) VALUES(OLD.user_id) ON CONFLICT DO NOTHING;
    UPDATE authorization_global SET revision=revision+1,
        blocked=blocked OR EXISTS (SELECT 1 FROM authorization_inputs WHERE user_id=OLD.user_id
            AND conversation=OLD.conversation_id AND task IS NULL)
        WHERE user_id=OLD.user_id;
    UPDATE authorization_inputs SET task='retired'
        WHERE user_id=OLD.user_id AND conversation=OLD.conversation_id AND task IS NULL;
END;
CREATE TRIGGER authorization_terminate AFTER UPDATE OF status ON agents
WHEN NEW.status='terminated' AND OLD.status!='terminated'
BEGIN
    DELETE FROM authorization_roots WHERE conversation_id=NEW.id;
END;

INSERT INTO schema_migrations VALUES (46,unixepoch());
COMMIT;
