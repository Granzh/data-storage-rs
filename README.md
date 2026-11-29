# File Storage

A single Rust binary serves an Axum/Tokio web app and provides database migration and account creation commands. Pages are rendered on the server. The upload page uses JavaScript to send file bytes directly to private S3 storage with progress reporting.

## Run locally with Docker Compose

Install Docker with the Compose plugin. From the repository root:

```sh
cp .env.example .env
docker compose up --build -d
docker compose ps -a
```

In PowerShell, use `Copy-Item .env.example .env`. The example values are disposable local credentials, not production secrets. If you change `LOCAL_DB_PASSWORD`, use URL-safe characters (the value is also interpolated into `DATABASE_URL`). Open **http://127.0.0.1:8080/login** (use `127.0.0.1`, not `localhost`, to match CORS) and choose **Create an account**. Once you've signed in, upload a file, open or copy the link under **Your files**, then revoke it.

Compose starts PostgreSQL and RustFS **1.0.7** (digest pinned), runs the one-shot `migrate` and `bucket-init` services, and starts two containers from the same Rust image behind Nginx. A healthy stack shows `migrate` and `bucket-init` exited with code 0. Only the two Nginx listeners are published, both on host loopback. PostgreSQL and object data persist across `docker compose down`; `docker compose down --volumes` deletes both named volumes and their data.

The app uses `http://storage:9000` inside Compose for verification and cleanup, but the AWS SDK signs browser URLs for `http://127.0.0.1:9000`. The second Nginx listener proxies these requests to RustFS, preserving the original `Host` (including port), request path and query, and conditional headers. It streams PUT bodies rather than buffering the file. Do not replace the hostname, port, or path of a presigned URL. Set `APP_PORT` and `S3_PORT` in `.env` if the defaults are occupied. Compose is intentionally local HTTP; do not publish the application service ports or reuse its development settings outside this stack.

### Verify failover and storage behavior

With the stack running and `testuser` created, run this on the host with Python 3.9 or newer:

```sh
python scripts/compose-smoke.py testuser
```

Enter the test account password when prompted. Use `--app-port` and `--s3-port` for non-default ports; use `--project` or `--env-file` if you started Compose with those options. The test temporarily stops and starts replicas, so use it only on a disposable stack. It runs both scenarios:

- Create on A and discard the response body after the server commits. Retry on B with the same session and key, inspect PostgreSQL for exactly one unchanged row, then complete concurrently on both replicas and assert that the share links match.
- Sign in through the load balancer, send the file directly to the signed storage endpoint, stop the replica that created the upload, and finish with the original session on the other replica. Download through the share link, compare bytes, revoke, and verify a 404 without a redirect.

The script also exercises RustFS through the storage proxy: browser CORS preflight and PUT response headers, rejection when the signed condition is missing, atomic create-only behavior for concurrent PUTs, and denial of anonymous reads. It prints the replica name and address from the proxy's local-only `X-Local-Upstream` response header, never share tokens or signed URLs. For startup diagnostics, use `docker compose logs migrate bucket-init` or `docker compose logs app-a app-b`.

## Run locally without Compose

Install stable Rust and start PostgreSQL 13 or later. Building the AWS SDK dependencies may require a native C toolchain and CMake. Create a local database, for example with `createdb -h localhost -U postgres file_storage`. Create a private, unversioned bucket on a local S3-compatible service that meets the requirements below. Set the following in PowerShell, substituting your local database and storage configuration.

```powershell
$env:DATABASE_URL = 'postgres://postgres:your-local-password@127.0.0.1:5432/file_storage'
$env:APP_ENV = 'development'
$env:APP_PUBLIC_BASE_URL = 'http://127.0.0.1:3000'
$env:AWS_REGION = 'us-east-1'
$env:APP_S3_BUCKET = 'file-storage-local'
$env:APP_S3_ENDPOINT = 'http://127.0.0.1:9000'
$env:APP_S3_ORIGIN = 'http://127.0.0.1:9000'
cargo run --locked -- migrate
cargo run --locked -- serve
```

Supply local-only credentials through the AWS SDK credential chain, such as `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` in your shell. In a POSIX shell, use `export NAME='value'` for each setting. Open `http://127.0.0.1:3000/login` to register and sign in.

## Create an account

1. Follow **Create an account** on the sign-in page, or open `/register` directly. No invitation or existing account is required.
2. Enter a username and type the same password twice. Usernames are case-insensitive and must be 1–64 ASCII letters, digits, periods, underscores, or hyphens. Passwords must be at least 12 characters and at most 1024 UTF-8 bytes.
3. After registration, the app returns you to `/login` and confirms the account was created. Sign in with the new credentials. The account is available on every replica that uses the same PostgreSQL database.

To provision an account manually, run `data-storage create-user <username>` (or `docker compose exec app-a data-storage create-user <username>` in the local stack). It prompts for the password twice without echoing it and uses the same rules as web registration.

## Run behind an HTTPS load balancer

For an AWS deployment with two private EC2 instances, HTTPS ALB, Multi-AZ RDS, and private S3, see the [Terraform deployment guide](deploy/aws/README.md).

Build with `cargo build --locked --release` and deploy the same binary to both VMs. Run `data-storage migrate` once against the shared PostgreSQL database with a role that can apply the schema, then start `data-storage serve` on each VM.

For container deployments, build the same binary with `docker build -t data-storage:release .`. The final image runs as an unprivileged user and defaults to `serve`; pass `migrate` as the command for a one-shot migration job. Supply production settings and workload credentials at runtime, use `APP_BIND=0.0.0.0:3000` inside the private container network, and leave `APP_S3_ENDPOINT` unset to use AWS S3. The Compose stack above is a local test environment, not a production deployment.

Terminate public TLS at the load balancer, route traffic to a private app listener, redirect public HTTP to HTTPS, and use `GET /healthz` for instance health checks. The endpoint returns HTTP 200 while the HTTP server is accepting requests and does not query PostgreSQL. Give the process time to drain connections on SIGTERM or Ctrl+C. Both VMs use the same public hostname and database. Sticky sessions are unnecessary.

| Setting | Default | Effect |
| --- | --- | --- |
| `DATABASE_URL` | Required | PostgreSQL URL. Use `sslmode=verify-full` and a trusted CA for production. |
| `APP_ENV` | `production` | Uses secure cookies in production. `development` permits local HTTP on a loopback bind by default. |
| `APP_DEV_ALLOW_NON_LOOPBACK` | `false` | Explicit development-only opt-in for private container networking. Never expose this listener outside the private network. |
| `APP_BIND` | `127.0.0.1:3000` | HTTP listener address. Set it to the address the load balancer can reach. |
| `APP_DB_MAX_CONNECTIONS` | `10` | Maximum PostgreSQL connections per running process. |
| `APP_SESSION_TTL_SECONDS` | `28800` | Fixed session lifetime between 60 seconds and seven days. |
| `APP_MAX_FILE_BYTES` | `104857600` (100 MiB) | Maximum declared and verified upload size, from 1 through 5,000,000,000 bytes. |
| `APP_PUBLIC_BASE_URL` | Required for `serve` | Public origin of the app (for example `https://files.example.com`), used to build absolute share links. HTTPS in production. Not inferred from request headers. |
| `AWS_REGION` | SDK region chain | Region of the bucket (must resolve). |
| `APP_S3_BUCKET` | Required for `serve` | Private, unversioned bucket shared by all replicas. |
| `APP_S3_ORIGIN` | Required for `serve` | Exact browser-facing storage origin, without a trailing slash. Used in the page's `connect-src` CSP and checked against each signed URL. HTTPS in production. |
| `APP_S3_ENDPOINT` | Unset | Optional S3 API origin. In production a custom endpoint must be HTTPS and uses virtual-hosted addressing. In development a custom endpoint uses path-style addressing, with browser URLs signed against `APP_S3_ORIGIN`. Both must reach the same bucket. |
| `RUST_LOG` | `info` | Filter for application JSON logs. Dependency diagnostics are not emitted because SDK and transport events can include signed URLs. |

Passwords use salted Argon2id hashes. PostgreSQL stores a digest of each random session token, the session's CSRF token, and its expiry. The browser receives a host-only, HTTP-only, SameSite=Lax cookie. Production cookies also use Secure and the `__Host-` prefix. Registration and sign-in each have their own cookie-backed CSRF token, and sign-out checks the session's CSRF token before deleting the shared session. Expired sessions are rejected on read. A database maintenance job can remove them with `DELETE FROM sessions WHERE expires_at <= now()`.

## Object storage

With the default endpoint, production uses an AWS S3 general-purpose bucket in its own region. Use a bucket name without dots for the normal virtual-hosted HTTPS endpoint, for example `APP_S3_ORIGIN=https://my-file-storage.s3.us-west-2.amazonaws.com` (use the endpoint for your AWS region and partition). Keep S3 Block Public Access enabled and bucket ownership enforced. Use an IAM workload role resolved by the AWS SDK; give it `s3:PutObject`, `s3:GetObject` (for HEAD, ranged reads and presigned downloads), and `s3:DeleteObject` on `arn:aws:s3:::BUCKET/uploads/*`, and `s3:ListBucket` on the dedicated bucket so HEAD of a missing object returns 404 rather than 403.

Keep versioning and Object Lock off so deletion actually removes the object. Do not let other writers overwrite or delete app-managed keys; as defense in depth, a bucket policy can deny writes to `uploads/*` lacking `s3:if-none-match`. Do not apply an expiration lifecycle rule to the upload prefix: ready and pending files use the same prefix.

For Selectel S3, use a private bucket with Virtual-Hosted addressing. Set `APP_S3_ENDPOINT=https://s3.<pool>.storage.selcloud.ru`, `APP_S3_ORIGIN=https://<bucket>.s3.<pool>.storage.selcloud.ru` and `AWS_REGION=<pool>` using the values for your bucket. Inject the Selectel S3 key pair through `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`.

Configure bucket CORS with the **app's** public origin, not the S3 origin. For example:

```json
[
  {
    "AllowedOrigins": ["https://files.example.com"],
    "AllowedMethods": ["PUT"],
    "AllowedHeaders": ["If-None-Match", "Content-Type"],
    "MaxAgeSeconds": 300
  }
]
```

Use `http://127.0.0.1:3000` for the example local app. The browser needs no exposed response headers. Downloads are top-level navigations, not cross-origin fetches, so GET does not need a bucket CORS rule. A local S3-compatible service must support:

- SigV4 query-presigned PUT with an unsigned payload and a **signed** `If-None-Match: *` header. It must reject the same URL with that header missing or changed, and enforce the precondition **atomically**: simultaneous PUTs to one key cannot both succeed. A PUT to an existing key must not overwrite it.
- CORS preflight and PUT responses permitting the browser origin and both request headers above. The signed endpoint hostname and port must be reachable from the browser without redirects or host rewriting.
- Strong read-after-write HEAD, returning the actual `Content-Length`, optional `Content-Type`, and 404 for absent objects; authenticated, idempotent DELETE of existing or missing objects.
- Authenticated single-range GET for the initial object bytes, and SigV4 query-presigned GET honoring the signed `response-content-type`, `response-content-disposition`, and `response-cache-control` overrides.

Do not use an emulator that merely accepts the conditional header without enforcing it. A quick compatibility check is to PUT a file using all returned headers, repeat the PUT and expect 412 (or a conflict for a concurrent request), then verify the original object still completes with its expected size. Check that CORS preflight succeeds from the actual app origin.

## Upload API and lifecycle

Both POSTs require the session cookie and the session's `X-CSRF-Token` (available in the signed-in upload page).

1. `POST /api/uploads` takes `Content-Type: application/json`, an `Idempotency-Key` (1–128 ASCII letters, digits, `-`, or `_`), and `{"filename":"example.txt","size":42}`. The filename must be a non-blank basename, 1–255 UTF-8 bytes, with no slash, backslash, or control characters; `.` and `..` are not allowed. Size is a nonnegative integer in bytes; an over-limit declaration for a new upload returns 413.
2. The API persists the pending row before signing a PUT. It returns HTTP 200 with `{"id":"123","status":"pending","put":{"url":"...","headers":{"if-none-match":"*","content-type":"application/octet-stream"}}}`. Treat `id` as an opaque string and the PUT URL as a temporary bearer credential. Reuse the same key and parameters to recover the same ID and storage key; the same owner and key with different valid parameters returns 409. Replays do not extend either deadline. `put` is `null` when no new PUT can be issued, including for ready and expired uploads.
3. Send the raw file as the PUT body with all returned headers, not as multipart form data. The URL is valid for at most five minutes from creation (and can expire earlier with temporary AWS credentials). Call `POST /api/uploads/{id}/complete` with no body within 15 minutes of creation. The server checks ownership (404 for another owner's ID), uses HEAD to compare actual and declared size and the current configured limit, and atomically records the verified metadata and random share token. The response includes `id`, `size`, `media_type`, `share_url` and `share_active`. A missing object returns 409, a size mismatch or over-limit object returns 422, and an expired upload returns 410. Repeating successful completion returns the same link and the current revocation state without accessing S3.
4. If PUT succeeded but completion failed, use **Retry completion** on the page (while it remains open), or call the same completion endpoint again. No retransmission is needed. If the PUT outcome is unknown, the page checks completion before offering another transfer. Once the completion deadline passes, use a new key to start over.

The browser's size declaration is untrusted. The service enforces the configured limit when issuing new uploads and again against HEAD before making an upload ready. The presigned PUT does not sign `Content-Length` or impose a range condition: an authenticated client with a URL can send more bytes than declared, and S3 may store and charge for them until cleanup. Axum's 8 KiB limit applies to app request bodies, not to the direct S3 transfer. If you need a hard limit before storage accepts bytes, use a different upload mechanism.

Each replica runs cleanup. PostgreSQL atomically claims a due pending row by changing it irreversibly to `expired` before any S3 DELETE. Completion can only turn an unexpired pending row into `ready`; if completion wins, cleanup cannot claim or delete it. Failed deletes or interrupted claims become eligible again after a minute. Expired rows are retained and rechecked daily after a successful delete: S3 can admit a request before URL expiry that finishes after an earlier delete. These tombstones and repeated idempotent DELETEs are an intentional storage/operations cost; deleting tombstones would also forget their idempotency keys. Use the same bucket and app settings on every replica, and keep app and database clocks synchronized.

## Share a file

1. Sign in, select a file, and upload it. After verification, the link appears under **Your files**. Use **Copy link** to share it. The owner can return to this list later; use **Older files** to see earlier uploads.
2. Anyone with the link can open `/f/{token}` without signing in. The app returns a non-cacheable redirect to a signed S3 GET valid for at most 60 seconds. Only ready files with active links can redirect; revoked, unknown, and non-ready links return 404.
3. The app checks at most the first 24 bytes of the stored object at completion. Only recognized PNG and JPEG signatures without a storage content encoding are eligible for inline display. This is format identification, not full image validation or malware scanning. Filename extensions and uploaded MIME headers do not decide preview behavior. Other files are served as `application/octet-stream` attachments with an encoded UTF-8 filename. Migration `0005_file_sharing.sql` gives existing ready API uploads links and serves them as attachments because their contents were not inspected.
4. Use **Revoke link** to stop issuing new signed URLs. The owner-only, CSRF-protected API is `POST /api/uploads/{id}/revoke`; repeating it succeeds without restoring or replacing the link. Revocation does not delete the file. Previously issued S3 URLs can remain usable until they expire, and a download already started can continue.

Treat both `/f/{token}` links and presigned storage URLs as bearer secrets. The app logs route templates rather than request paths and does not log redirect locations. Configure load balancers, reverse proxies, and storage-side logging so they do not retain share paths, signed query strings, or sensitive response headers. Protect database access and backups because share tokens are stored there.

## Checks

```text
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo test --locked -- --ignored
```

Run the last command with `DATABASE_URL` set to a disposable PostgreSQL server and a role that can create databases. SQLx applies the embedded migrations to fresh test databases. The tests exercise registration and sign-in across replicas, concurrent registration, shared sessions, upload ownership, idempotency, verification, cleanup races, and public link access and revocation. Storage tests use the AWS SDK against a loopback HEAD/ranged GET/DELETE stub and do not require an AWS account.
