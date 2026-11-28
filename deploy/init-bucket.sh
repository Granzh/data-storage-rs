#!/bin/sh
set -eu

s3() {
    curl --silent --show-error --connect-timeout 2 --max-time 10 \
        --aws-sigv4 aws:amz:us-east-1:s3 \
        --user "$LOCAL_S3_ACCESS_KEY:$LOCAL_S3_SECRET_KEY" "$@"
}

bucket=http://storage:9000/local-files
attempt=0
while :; do
    code=$(s3 --head --output /dev/null --write-out '%{http_code}' "$bucket" 2>/dev/null) || code=000
    case "$code" in
        200) break ;;
        404) s3 --fail -X PUT "$bucket"; break ;;
        000|500|503) ;;
        *) echo "Bucket readiness failed (HTTP $code)." >&2; exit 1 ;;
    esac
    attempt=$((attempt + 1))
    if [ "$attempt" -ge 45 ]; then
        echo "Timed out waiting for object storage." >&2
        exit 1
    fi
    sleep 2
done

s3 --fail -X PUT -H 'Content-Type: application/xml' --data-binary @- "$bucket?cors" <<EOF
<CORSConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <CORSRule>
    <AllowedOrigin>$ALLOWED_ORIGIN</AllowedOrigin>
    <AllowedMethod>PUT</AllowedMethod>
    <AllowedHeader>If-None-Match</AllowedHeader>
    <AllowedHeader>Content-Type</AllowedHeader>
    <MaxAgeSeconds>300</MaxAgeSeconds>
  </CORSRule>
</CORSConfiguration>
EOF
echo "Private bucket and browser CORS are ready."
