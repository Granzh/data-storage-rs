ALTER TABLE files ADD COLUMN share_token text;

-- PostgreSQL 13+ provides gen_random_uuid() without an extension. Two v4
-- UUIDs give existing ready uploads 244 random bits. Their media type was
-- not inspected, so serve them as attachments.
UPDATE files
SET share_token = replace(gen_random_uuid()::text || gen_random_uuid()::text, '-', ''),
    verified_media_type = 'application/octet-stream'
WHERE status = 'ready' AND idempotency_key IS NOT NULL;

ALTER TABLE files
    ADD UNIQUE (share_token),
    ADD CHECK (share_token IS NULL OR share_token ~ '^[0-9a-f]{64}$'),
    ADD CHECK (idempotency_key IS NULL OR status <> 'ready' OR share_token IS NOT NULL);

CREATE INDEX files_owner_ready_idx ON files (owner_id, id DESC)
    WHERE status = 'ready' AND share_token IS NOT NULL;
