ALTER TABLE plugins ADD COLUMN enabled_origin TEXT NOT NULL DEFAULT 'auto' CHECK(enabled_origin IN ('auto', 'user'));
ALTER TABLE plugins ADD COLUMN last_detected INTEGER CHECK(last_detected IN (0, 1));
UPDATE plugins SET enabled_origin = 'user' WHERE enabled = 0;
