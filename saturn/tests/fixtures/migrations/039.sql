INSERT INTO agents (id,title,model,last_activity,created_at) VALUES ('waiter-039','Waiter','test',0,0);
INSERT INTO integrations (id,kind,node_type,title,config,created_by_kind,created_by_id,created_at,updated_at)
VALUES ('mcp-039','mcp','mcp','Remote MCP','{"server_kind":"http"}','agent','waiter-039',0,0);
INSERT INTO mcp_authorization_waiters (integration_id,agent_id) VALUES ('mcp-039','waiter-039');
-- expect
SELECT EXISTS(SELECT 1 FROM mcp_authorization_waiters WHERE integration_id='mcp-039' AND agent_id='waiter-039');
