SELECT 1;
-- expect
SELECT (SELECT COUNT(*) FROM pragma_table_info('approval_launcher_pins'))=6 AND (SELECT COUNT(*) FROM pragma_table_info('approval_saturn_writes'))=3;
