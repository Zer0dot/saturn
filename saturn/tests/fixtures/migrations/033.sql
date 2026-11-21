INSERT INTO agents (id,title,model,model_tier,last_activity,created_at)
VALUES ('f033-direct','F033 direct','cheap',NULL,0,0), ('f033-tier','F033 tier',NULL,'cheap',0,0);
-- expect
SELECT model = 'cheap' AND model_tier IS NULL FROM agents WHERE id='f033-direct';
SELECT model IS NULL AND model_tier = 'cheap' FROM agents WHERE id='f033-tier';
