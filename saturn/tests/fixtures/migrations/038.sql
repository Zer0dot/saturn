SELECT 1;
-- expect
SELECT (SELECT COUNT(*) FROM pragma_table_info('mcp_oauth'))=4 AND (SELECT COUNT(*) FROM pragma_table_info('mcp_oauth_states'))=5;
