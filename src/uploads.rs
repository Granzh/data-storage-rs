use std::{
    collections::BTreeMap,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, ensure};
use aws_config::BehaviorVersion;
use aws_sdk_s3::{
    Client,
    config::{RequestChecksumCalculation, timeout::TimeoutConfig},
    presigning::PresigningConfig,
};
use axum::{
    Json,
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use time::OffsetDateTime;
use url::Url;

use crate::{auth, config::setting};

const MAX_SINGLE_PUT_BYTES: i64 = 5_000_000_000;
const PUT_TTL_SECONDS: i32 = 300;
const COMPLETION_TTL_SECONDS: i32 = 900;
const DOWNLOAD_TTL_SECONDS: u64 = 60;
const PREVIEW_BYTES: usize = 24;
const ATTACHMENT_TYPE: &str = "application/octet-stream";
const SHARE_PAGE_SIZE: usize = 30;

/// Storage client and upload policy shared by handlers and the cleanup worker.
///
/// `origin` is the exact browser-facing S3 origin allowed by CSP. One
/// deployment must use the same bucket and configuration on every replica.
#[derive(Clone)]
pub(crate) struct Uploads {
    client: Client,
    signer: Client,
    bucket: String,
    pub(crate) origin: String,
    max_bytes: i64,
    public_base: Url,
}

/// Raw creation parameters; validation occurs before a row is created.
#[derive(Deserialize)]
pub(crate) struct CreateUpload {
    pub(crate) filename: String,
    pub(crate) size: i64,
}

/// Response identifying an upload, with a PUT target only while it can be used.
#[derive(Serialize)]
pub(crate) struct CreatedUpload {
    id: String,
    status: String,
    put: Option<PresignedPut>,
}

/// A short-lived URL with the exact non-Host headers required by the signature.
#[derive(Serialize)]
struct PresignedPut {
    url: String,
    headers: BTreeMap<String, String>,
}

/// Persisted ready-file metadata and its stable link, including revocation state.
#[derive(Serialize)]
pub(crate) struct CompletedUpload {
    id: String,
    size: i64,
    media_type: String,
    share_url: String,
    share_active: bool,
}

/// An owner-scoped upload row. Ready rows have both verified metadata fields.
#[derive(sqlx::FromRow)]
struct UploadRow {
    id: i64,
    object_key: String,
    original_filename: String,
    declared_size: i64,
    verified_size: Option<i64>,
    verified_media_type: Option<String>,
    share_token: Option<String>,
    share_revoked_at: Option<OffsetDateTime>,
    status: String,
    put_expires_at: OffsetDateTime,
    unexpired: bool,
}

/// An expired row claimed for one deletion attempt; `lease` fences stale results.
#[derive(sqlx::FromRow)]
struct CleanupClaim {
    id: i64,
    object_key: String,
    lease: OffsetDateTime,
}

/// An owner-visible file; revoked links are omitted from the management page.
pub(crate) struct OwnedShare {
    pub(crate) id: i64,
    pub(crate) filename: String,
    pub(crate) url: Option<String>,
}

pub(crate) enum UploadError {
    Client(StatusCode, &'static str),
    Internal(anyhow::Error),
}

impl From<sqlx::Error> for UploadError {
    /// Retains the SQLSTATE but not details that may contain share tokens.
    fn from(error: sqlx::Error) -> Self {
        let code = error.as_database_error().and_then(|e| e.code());
        Self::Internal(anyhow::anyhow!(
            "upload database operation failed (SQLSTATE {code:?})"
        ))
    }
}

impl From<anyhow::Error> for UploadError {
    /// Retains an internal error without exposing it to the browser.
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

impl IntoResponse for UploadError {
    /// Sends a JSON error, logging internal errors without returning their details.
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::Client(status, message) => (status, message),
            Self::Internal(error) => {
                tracing::error!(%error, "upload operation failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Upload operation failed. Try again.",
                )
            }
        };
        (status, Json(serde_json::json!({ "error": message }))).into_response()
    }
}

impl Uploads {
    /// Loads S3 settings and the default AWS region/credential provider chain.
    ///
    /// Production supports AWS endpoint resolution or a custom HTTPS virtual-hosted endpoint.
    /// Development can opt into a custom, path-style S3 endpoint.
    pub(crate) async fn from_env(production: bool) -> Result<Self> {
        let bucket = setting("APP_S3_BUCKET", "")?;
        ensure!(!bucket.is_empty(), "APP_S3_BUCKET is required");
        let public_base = public_base(&setting("APP_PUBLIC_BASE_URL", "")?, production)?;
        let origin_value = setting("APP_S3_ORIGIN", "")?;
        let origin =
            Url::parse(&origin_value).context("APP_S3_ORIGIN must be an HTTP(S) origin")?;
        ensure!(
            origin.origin().ascii_serialization() == origin_value
                && origin_value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-.:/[]".contains(&b))
                && (origin.scheme() == "https" || (!production && origin.scheme() == "http")),
            "APP_S3_ORIGIN must be an HTTP(S) origin without a trailing slash (HTTPS in production)"
        );
        let endpoint = setting("APP_S3_ENDPOINT", "")?;
        if production && !endpoint.is_empty() {
            let base = Url::parse(&endpoint).context("APP_S3_ENDPOINT must be an HTTPS origin")?;
            ensure!(
                base.scheme() == "https" && base.origin().ascii_serialization() == endpoint,
                "APP_S3_ENDPOINT must be an HTTPS origin without a trailing slash"
            );
            let host = endpoint.trim_start_matches("https://");
            ensure!(
                origin_value == format!("https://{bucket}.{host}"),
                "APP_S3_ORIGIN must match the virtual-hosted bucket on APP_S3_ENDPOINT"
            );
        }
        let max_bytes = setting("APP_MAX_FILE_BYTES", "104857600")?
            .parse::<i64>()
            .context("APP_MAX_FILE_BYTES must be an integer")?;
        ensure!(
            (1..=MAX_SINGLE_PUT_BYTES).contains(&max_bytes),
            "APP_MAX_FILE_BYTES must be between 1 and {MAX_SINGLE_PUT_BYTES}"
        );
        let sdk = aws_config::load_defaults(BehaviorVersion::latest()).await;
        ensure!(sdk.region().is_some(), "an AWS region is required");
        let mut builder = aws_sdk_s3::config::Builder::from(&sdk)
            .timeout_config(
                TimeoutConfig::builder()
                    .operation_timeout(Duration::from_secs(15))
                    .operation_attempt_timeout(Duration::from_secs(5))
                    .build(),
            )
            // The browser supplies the body, so do not calculate a checksum
            // for the empty SDK body used to construct the signature.
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired);
        let (client, signer) = if !production && !endpoint.is_empty() {
            let builder = builder.force_path_style(true);
            // Server operations use the private endpoint. Presigning is
            // local and binds the URL to the browser-facing origin instead.
            (
                Client::from_conf(builder.clone().endpoint_url(endpoint).build()),
                Client::from_conf(builder.endpoint_url(&origin_value).build()),
            )
        } else {
            // Use the explicit endpoint or restore default AWS endpoint resolution.
            builder.set_endpoint_url((!endpoint.is_empty()).then_some(endpoint));
            let client = Client::from_conf(builder.build());
            (client.clone(), client)
        };
        Ok(Self {
            client,
            signer,
            bucket,
            public_base,
            origin: origin_value,
            max_bytes,
        })
    }

    /// Inserts or retrieves the owner's upload before signing any PUT request.
    ///
    /// A replay with different parameters conflicts. A replay never extends
    /// either deadline or issues a PUT for a ready or expired upload.
    pub(crate) async fn create(
        &self,
        pool: &PgPool,
        owner: i64,
        key: &str,
        input: CreateUpload,
    ) -> Result<CreatedUpload, UploadError> {
        validate(&input, key)?;
        // INSERT ... SELECT gates only new rows on the current size limit.
        // ON CONFLICT serializes concurrent creation for an owner/key and
        // returns the committed row even if its insert began concurrently.
        let row: Option<UploadRow> = sqlx::query_as(
            "INSERT INTO files
                (owner_id, object_key, original_filename, declared_size,
                 idempotency_key, put_expires_at, upload_expires_at, cleanup_after)
             SELECT $1, $2, $3, $4, $5,
                    started + make_interval(secs => $6::integer),
                    started + make_interval(secs => $7::integer),
                    started + make_interval(secs => $7::integer)
             FROM (SELECT clock_timestamp() AS started) t
             WHERE $4::bigint <= $8::bigint
             ON CONFLICT (owner_id, idempotency_key)
             DO UPDATE SET idempotency_key = EXCLUDED.idempotency_key
             RETURNING *, upload_expires_at > clock_timestamp() AS unexpired",
        )
        .bind(owner)
        .bind(format!("uploads/{}", hex::encode(auth::random_token()?)))
        .bind(&input.filename)
        .bind(input.size)
        .bind(key)
        .bind(PUT_TTL_SECONDS)
        .bind(COMPLETION_TTL_SECONDS)
        .bind(self.max_bytes)
        .fetch_optional(pool)
        .await?;
        let row = match row {
            Some(row) => row,
            None => sqlx::query_as(
                "SELECT *, upload_expires_at > clock_timestamp() AS unexpired
                 FROM files WHERE owner_id = $1 AND idempotency_key = $2",
            )
            .bind(owner)
            .bind(key)
            .fetch_optional(pool)
            .await?
            .ok_or(UploadError::Client(
                StatusCode::PAYLOAD_TOO_LARGE,
                "File exceeds the configured size limit.",
            ))?,
        };
        if row.original_filename != input.filename || row.declared_size != input.size {
            return Err(UploadError::Client(
                StatusCode::CONFLICT,
                "Idempotency key was already used with different parameters.",
            ));
        }
        let mut status = row.status;
        let mut put = None;
        if status == "pending" {
            let now = SystemTime::now();
            let deadline = SystemTime::from(row.put_expires_at);
            let remaining = deadline.duration_since(now).unwrap_or_default().as_secs();
            if !row.unexpired {
                status = "expired".into();
            } else if remaining > 0 && row.declared_size <= self.max_bytes {
                put = Some(self.presign(&row.object_key, now, remaining).await?);
            }
        }
        Ok(CreatedUpload {
            id: row.id.to_string(),
            status,
            put,
        })
    }

    /// Signs a conditional PUT for at most the remaining whole seconds.
    ///
    /// Rejects a resolved endpoint that does not match the browser's CSP origin.
    async fn presign(&self, key: &str, now: SystemTime, remaining: u64) -> Result<PresignedPut> {
        let config = PresigningConfig::builder()
            .start_time(now)
            .expires_in(Duration::from_secs(remaining.min(PUT_TTL_SECONDS as u64)))
            .build()?;
        let request = self
            .signer
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .if_none_match("*")
            .content_type("application/octet-stream")
            .presigned(config);
        let signed = tokio::time::timeout(Duration::from_secs(15), request)
            .await
            .context("timed out signing S3 PUT")?
            .context("signing S3 PUT")?;
        let url = signed.uri().to_string();
        let parsed = Url::parse(&url)?;
        ensure!(
            parsed.origin().ascii_serialization() == self.origin,
            "presigned URL origin does not match APP_S3_ORIGIN"
        );
        let signed_headers = parsed
            .query_pairs()
            .find_map(|(name, value)| (name == "X-Amz-SignedHeaders").then_some(value))
            .context("S3 presigned URL omitted its signed header list")?;
        let headers: BTreeMap<String, String> = signed
            .headers()
            .filter(|(name, _)| matches!(*name, "if-none-match" | "content-type"))
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        ensure!(
            headers
                .get("if-none-match")
                .is_some_and(|value| value == "*")
                && signed_headers
                    .split(';')
                    .any(|name| name == "if-none-match")
                && signed_headers
                    .split(';')
                    .all(|name| name == "host" || headers.contains_key(name)),
            "S3 presigned URL did not sign a browser-compatible create-only PUT"
        );
        Ok(PresignedPut { url, headers })
    }

    /// Verifies storage metadata and makes a still-pending, unexpired row ready.
    ///
    /// The storage request happens outside the database transaction. A
    /// conditional UPDATE decides the race with other completions and cleanup.
    /// A replay of a ready row needs no storage access.
    pub(crate) async fn complete(
        &self,
        pool: &PgPool,
        owner: i64,
        id: i64,
    ) -> Result<CompletedUpload, UploadError> {
        let row = upload_by_id(pool, owner, id).await?;
        if row.status == "ready" {
            return self.ready(row);
        }
        if row.status != "pending" || !row.unexpired {
            return Err(expired());
        }
        let head = self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(&row.object_key)
            .send()
            .await;
        // If the object is missing, completion may have lost to cleanup while
        // HEAD was in flight. Re-read the row before reporting a retryable miss.
        let head = match head {
            Ok(head) => head,
            Err(error) => {
                let current = upload_by_id(pool, owner, id).await?;
                if current.status == "ready" {
                    return self.ready(current);
                }
                if current.status != "pending" || !current.unexpired {
                    return Err(expired());
                }
                if error
                    .raw_response()
                    .is_some_and(|r| r.status().as_u16() == 404)
                {
                    return Err(UploadError::Client(
                        StatusCode::CONFLICT,
                        "The uploaded object is not available yet.",
                    ));
                }
                return Err(anyhow::Error::new(error)
                    .context("checking S3 object")
                    .into());
            }
        };
        let size = head
            .content_length()
            .context("S3 HEAD omitted object length")?;
        if size < 0 || size > self.max_bytes || size != row.declared_size {
            return Err(UploadError::Client(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Stored file size does not match the declaration or exceeds the current limit.",
            ));
        }
        let media_type = if size >= 3 && head.content_encoding().is_none() {
            self.inspect_prefix(&row.object_key, size).await?
        } else {
            ATTACHMENT_TYPE
        };
        let token = hex::encode(auth::random_token()?);
        let updated: Option<UploadRow> = sqlx::query_as(
            "UPDATE files SET status = 'ready', verified_size = $3,
                              verified_media_type = $4, cleanup_after = NULL, share_token = $5
             WHERE id = $1 AND owner_id = $2 AND status = 'pending'
               AND upload_expires_at > clock_timestamp()
             RETURNING *, upload_expires_at > clock_timestamp() AS unexpired",
        )
        .bind(id)
        .bind(owner)
        .bind(size)
        .bind(media_type)
        .bind(token)
        .fetch_optional(pool)
        .await?;
        let row = match updated {
            Some(row) => row,
            None => upload_by_id(pool, owner, id).await?,
        };
        if row.status == "ready" {
            self.ready(row)
        } else {
            Err(expired())
        }
    }

    /// Reads a small prefix and never buffers the whole object.
    async fn inspect_prefix(&self, key: &str, size: i64) -> Result<&'static str, UploadError> {
        let limit = size.min(PREVIEW_BYTES as i64) as usize;
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut object = self
                .client
                .get_object()
                .bucket(&self.bucket)
                .key(key)
                .range(format!("bytes=0-{}", limit - 1))
                .send()
                .await
                .map_err(|_| anyhow::anyhow!("reading S3 object prefix failed"))?;
            if object.content_encoding().is_some() {
                return Ok(ATTACHMENT_TYPE);
            }
            let mut prefix = [0; PREVIEW_BYTES];
            let mut length = 0;
            while length < limit {
                let Some(chunk) = object
                    .body
                    .try_next()
                    .await
                    .map_err(|_| anyhow::anyhow!("streaming S3 object prefix failed"))?
                else {
                    break;
                };
                let count = chunk.len().min(limit - length);
                prefix[length..length + count].copy_from_slice(&chunk[..count]);
                length += count;
            }
            Ok(raster_type(&prefix[..length]).unwrap_or(ATTACHMENT_TYPE))
        })
        .await
        .context("timed out inspecting uploaded object")?
    }

    /// Returns a freshly signed GET only for a ready, unrevoked capability.
    ///
    /// Holds a shared row lock during signing so revocation cannot commit
    /// before an in-flight signer finishes authorizing its URL.
    pub(crate) async fn download(
        &self,
        pool: &PgPool,
        token: &str,
    ) -> Result<Option<HeaderValue>, UploadError> {
        if token.len() != 64
            || !token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Ok(None);
        }
        let mut tx = pool.begin().await?;
        let file: Option<(String, String, String)> = sqlx::query_as(
            "SELECT object_key, original_filename, verified_media_type FROM files
             WHERE share_token = $1 AND status = 'ready' AND share_revoked_at IS NULL FOR SHARE",
        )
        .bind(token)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((key, name, media_type)) = file else {
            return Ok(None);
        };
        let (media_type, disposition) = match media_type.as_str() {
            "image/png" | "image/jpeg" => (media_type.as_str(), "inline".to_owned()),
            _ => (ATTACHMENT_TYPE, attachment(&name)),
        };
        let config = PresigningConfig::expires_in(Duration::from_secs(DOWNLOAD_TTL_SECONDS))
            .context("invalid download signing duration")?;
        let request = self
            .signer
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .response_content_type(media_type)
            .response_content_disposition(disposition)
            .response_cache_control("private, no-store")
            .presigned(config);
        let signed = tokio::time::timeout(Duration::from_secs(5), request)
            .await
            .context("timed out signing S3 download")?
            .map_err(|_| anyhow::anyhow!("signing S3 download failed"))?;
        let mut location = HeaderValue::from_str(signed.uri())
            .map_err(|_| anyhow::anyhow!("invalid S3 download redirect"))?;
        location.set_sensitive(true);
        tx.commit().await?;
        Ok(Some(location))
    }

    /// Revokes the owner's ready link, returning false if no such file belongs to them.
    pub(crate) async fn revoke(pool: &PgPool, owner: i64, id: i64) -> Result<bool, UploadError> {
        let result = sqlx::query(
            "UPDATE files SET share_revoked_at = COALESCE(share_revoked_at, clock_timestamp())
             WHERE id = $1 AND owner_id = $2 AND status = 'ready' AND share_token IS NOT NULL",
        )
        .bind(id)
        .bind(owner)
        .execute(pool)
        .await?;
        Ok(result.rows_affected() != 0)
    }

    /// Lists one reverse-ID page of ready files owned by the signed-in account.
    pub(crate) async fn owned_shares(
        &self,
        pool: &PgPool,
        owner: i64,
        before: Option<i64>,
    ) -> Result<(Vec<OwnedShare>, Option<i64>), UploadError> {
        let rows: Vec<(i64, String, Option<String>)> = sqlx::query_as(
            "SELECT id, original_filename,
                    CASE WHEN share_revoked_at IS NULL THEN share_token END
             FROM files WHERE owner_id = $1 AND status = 'ready' AND share_token IS NOT NULL
               AND id < $2
             ORDER BY id DESC LIMIT $3",
        )
        .bind(owner)
        .bind(before.unwrap_or(i64::MAX))
        .bind((SHARE_PAGE_SIZE + 1) as i64)
        .fetch_all(pool)
        .await?;
        let next = rows
            .get(SHARE_PAGE_SIZE)
            .map(|_| rows[SHARE_PAGE_SIZE - 1].0);
        let files = rows
            .into_iter()
            .take(SHARE_PAGE_SIZE)
            .map(|(id, filename, token)| OwnedShare {
                id,
                filename,
                url: token.map(|token| self.share_url(&token)),
            })
            .collect();
        Ok((files, next))
    }

    /// Builds a share URL using only the configured application origin and stored token.
    fn share_url(&self, token: &str) -> String {
        let mut url = self.public_base.clone();
        url.set_path(&format!("/f/{token}"));
        url.into()
    }

    /// Projects persisted metadata and the original link, even after revocation.
    fn ready(&self, row: UploadRow) -> Result<CompletedUpload, UploadError> {
        Ok(CompletedUpload {
            id: row.id.to_string(),
            size: row
                .verified_size
                .context("ready upload has no verified size")?,
            media_type: row
                .verified_media_type
                .context("ready upload has no verified media type")?,
            share_url: self.share_url(&row.share_token.context("ready upload has no share token")?),
            share_active: row.share_revoked_at.is_none(),
        })
    }

    /// Processes one due row, returning whether a deletion was attempted.
    ///
    /// Commits the irreversible pending-to-expired transition before calling S3.
    /// Failed deletes are retried; successful ones remain eligible for later
    /// sweeps because a request accepted before URL expiry can finish late.
    pub(crate) async fn cleanup_once(&self, pool: &PgPool) -> Result<bool> {
        let claim: Option<CleanupClaim> = sqlx::query_as(
            "WITH candidate AS (
                SELECT id FROM files
                WHERE cleanup_after <= now() AND status IN ('pending', 'expired')
                ORDER BY cleanup_after, id LIMIT 1 FOR UPDATE SKIP LOCKED
             )
             UPDATE files f SET status = 'expired', cleanup_after = now() + interval '1 minute'
             FROM candidate WHERE f.id = candidate.id
             RETURNING f.id, f.object_key, f.cleanup_after AS lease",
        )
        .fetch_optional(pool)
        .await?;
        let Some(claim) = claim else {
            return Ok(false);
        };
        let deleted = self
            .client
            .delete_object()
            .bucket(&self.bucket)
            .key(&claim.object_key)
            .send()
            .await;
        match deleted {
            Ok(_) => {
                sqlx::query(
                    "UPDATE files SET cleanup_after = now() + interval '1 day'
                     WHERE id = $1 AND status = 'expired' AND cleanup_after = $2",
                )
                .bind(claim.id)
                .bind(claim.lease)
                .execute(pool)
                .await?;
            }
            Err(error) => {
                // The claim's lease already schedules the next attempt.
                tracing::warn!(id = claim.id, %error, "deleting expired S3 object; will retry");
            }
        }
        Ok(true)
    }

    /// Processes due cleanup work and polls for more when idle or after a DB error.
    pub(crate) async fn cleanup_loop(self, pool: PgPool) {
        loop {
            match self.cleanup_once(&pool).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => tracing::warn!(%error, "upload cleanup failed; will retry"),
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    /// Builds an SDK client for a local test endpoint with dummy credentials and no retries.
    #[cfg(test)]
    pub(crate) fn test_at(origin: String, max_bytes: i64) -> Self {
        use aws_sdk_s3::config::{Credentials, Region, retry::RetryConfig};

        let config = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(Credentials::new("test", "test", None, None, "test"))
            .endpoint_url(&origin)
            .force_path_style(true)
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .retry_config(RetryConfig::disabled())
            .build();
        let client = Client::from_conf(config);
        Self {
            signer: client.clone(),
            client,
            bucket: "test-bucket".into(),
            origin,
            max_bytes,
            public_base: Url::parse("https://files.example.test").unwrap(),
        }
    }
}

/// Validates a basename, nonnegative byte count, and a bounded opaque key.
fn validate(input: &CreateUpload, key: &str) -> Result<(), UploadError> {
    let name = input.filename.as_str();
    if name.trim().is_empty()
        || name.len() > 255
        || matches!(name, "." | "..")
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return Err(UploadError::Client(
            StatusCode::BAD_REQUEST,
            "Filename must be a basename of 1–255 UTF-8 bytes without control characters.",
        ));
    }
    if input.size < 0 {
        return Err(UploadError::Client(
            StatusCode::BAD_REQUEST,
            "Size must be a nonnegative integer.",
        ));
    }
    if key.is_empty()
        || key.len() > 128
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(UploadError::Client(
            StatusCode::BAD_REQUEST,
            "Provide a valid Idempotency-Key header.",
        ));
    }
    Ok(())
}

/// Loads the upload only if it belongs to this owner and was created by the API.
async fn upload_by_id(pool: &PgPool, owner: i64, id: i64) -> Result<UploadRow, UploadError> {
    sqlx::query_as(
        "SELECT *, upload_expires_at > clock_timestamp() AS unexpired
         FROM files WHERE id = $1 AND owner_id = $2 AND idempotency_key IS NOT NULL",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(pool)
    .await?
    .ok_or(UploadError::Client(
        StatusCode::NOT_FOUND,
        "Upload not found.",
    ))
}

/// Accepts an application origin, allowing HTTP only in development.
fn public_base(value: &str, production: bool) -> Result<Url> {
    let url = Url::parse(value).context("APP_PUBLIC_BASE_URL must be an HTTP(S) origin")?;
    let origin = url.origin().ascii_serialization();
    ensure!(
        (value == origin || value.strip_suffix('/') == Some(origin.as_str()))
            && (url.scheme() == "https" || (!production && url.scheme() == "http")),
        "APP_PUBLIC_BASE_URL must be an HTTP(S) origin (HTTPS in production)"
    );
    Ok(url)
}

/// Recognizes only narrow raster signatures; this is not full image decoding.
fn raster_type(prefix: &[u8]) -> Option<&'static str> {
    if prefix.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR")
        && prefix.len() >= 24
        && prefix[16..20] != [0; 4]
        && prefix[20..24] != [0; 4]
    {
        Some("image/png")
    } else if prefix.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else {
        None
    }
}

/// Builds an ASCII Content-Disposition with an RFC 8187 UTF-8 filename.
fn attachment(name: &str) -> String {
    use std::fmt::Write;

    let mut encoded = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "%{byte:02X}").expect("writing to String cannot fail");
        }
    }
    format!("attachment; filename=\"download\"; filename*=UTF-8''{encoded}")
}

/// Returns the terminal error for an upload that can no longer become ready.
fn expired() -> UploadError {
    UploadError::Client(StatusCode::GONE, "This upload has expired.")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only supported raster signatures can opt into inline rendering.
    #[test]
    fn raster_preview_allowlist() {
        assert_eq!(raster_type(b"\xff\xd8\xff\xe0"), Some("image/jpeg"));
        assert_eq!(raster_type(b"\x89PNG\r\n\x1a\n"), None);
        assert_eq!(raster_type(b"GIF89a"), None);
        assert_eq!(
            raster_type(b"<svg xmlns='http://www.w3.org/2000/svg'>"),
            None
        );
    }

    /// Checks the actual AWS SDK signature and the browser's required headers.
    #[tokio::test]
    async fn presigned_put_requires_create_only_header() {
        let uploads = Uploads::test_at("http://127.0.0.1:9000".into(), 100);
        let put = uploads
            .presign("uploads/example", SystemTime::now(), 37)
            .await
            .unwrap();
        let url = Url::parse(&put.url).unwrap();
        let query: BTreeMap<_, _> = url.query_pairs().collect();
        assert_eq!(url.path(), "/test-bucket/uploads/example");
        assert_eq!(query["X-Amz-Expires"], "37");
        assert!(
            query["X-Amz-SignedHeaders"]
                .split(';')
                .any(|h| h == "if-none-match")
        );
        assert_eq!(put.headers["if-none-match"], "*");
        assert_eq!(put.headers["content-type"], "application/octet-stream");
        assert!(!put.headers.contains_key("content-length"));
    }
}
