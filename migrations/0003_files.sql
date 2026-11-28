CREATE TABLE files (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    owner_id bigint NOT NULL REFERENCES users (id),
    object_key text NOT NULL UNIQUE CHECK (object_key <> ''),
    original_filename text NOT NULL CHECK (original_filename <> ''),
    declared_size bigint NOT NULL CHECK (declared_size >= 0),
    verified_size bigint CHECK (verified_size >= 0),
    verified_media_type text CHECK (verified_media_type <> ''),
    status text NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'ready', 'failed', 'expired', 'deleted')),
    upload_expires_at timestamptz NOT NULL,
    share_revoked_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    CHECK ((verified_size IS NULL) = (verified_media_type IS NULL)),
    CHECK (status <> 'ready' OR verified_size IS NOT NULL)
);

CREATE INDEX files_owner_id_idx ON files (owner_id);
CREATE INDEX files_pending_expiry_idx ON files (upload_expires_at) WHERE status = 'pending';
