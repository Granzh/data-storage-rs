ALTER TABLE files
    ADD COLUMN idempotency_key text,
    ADD COLUMN put_expires_at timestamptz,
    ADD COLUMN cleanup_after timestamptz,
    ADD UNIQUE (owner_id, idempotency_key),
    ADD CHECK ((idempotency_key IS NULL) = (put_expires_at IS NULL)),
    ADD CHECK (put_expires_at <= upload_expires_at),
    ADD CHECK (
        (cleanup_after IS NOT NULL) =
            (idempotency_key IS NOT NULL AND status IN ('pending', 'expired'))
    ),
    ADD CHECK (
        idempotency_key IS NULL OR status <> 'pending' OR cleanup_after = upload_expires_at
    );

-- Only rows created by the upload API have storage cleanup scheduled.
CREATE INDEX files_upload_cleanup_idx ON files (cleanup_after, id)
    WHERE cleanup_after IS NOT NULL;
