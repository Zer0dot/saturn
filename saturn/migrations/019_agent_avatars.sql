-- Avatar state: cropped square render, the original upload it was cut from,
-- and the crop transform (JSON) that restores the editor over the original.
BEGIN;
ALTER TABLE agents ADD COLUMN avatar_path TEXT;
ALTER TABLE agents ADD COLUMN avatar_source_path TEXT;
ALTER TABLE agents ADD COLUMN avatar_transform TEXT;
COMMIT;
