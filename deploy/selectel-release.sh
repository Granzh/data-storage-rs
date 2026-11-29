#!/usr/bin/env bash
set -euo pipefail

: "${SERVER_1_IP:?Set SERVER_1_IP}"
: "${SERVER_2_IP:?Set SERVER_2_IP}"
: "${DEPLOY_SSH_USER:?Set DEPLOY_SSH_USER}"
: "${APP_DIR:?Set APP_DIR to the directory containing .env on each server}"
: "${APP_IMAGE:?Missing image from build job}"
: "${REGISTRY_URL:?Set REGISTRY_URL}"
: "${REGISTRY_USERNAME:?Set REGISTRY_USERNAME}"
: "${REGISTRY_PASSWORD:?Set REGISTRY_PASSWORD}"

if [[ $SERVER_1_IP == "$SERVER_2_IP" || $APP_DIR != /* || ! $APP_IMAGE =~ @sha256:[0-9a-f]{64}$ ]]; then
    echo "Expected two distinct servers, an absolute APP_DIR, and an image digest." >&2
    exit 1
fi

compose_file=$(dirname -- "$0")/docker-compose.prod.yml
postgres_ca=$(mktemp)
trap 'rm -f "$postgres_ca"' EXIT
curl --proto '=https' --proto-redir '=https' --fail --silent --show-error \
    --location --retry 3 --connect-timeout 10 --max-time 45 \
    --output "$postgres_ca" https://storage.dbaas.selcloud.ru/CA.pem
openssl crl2pkcs7 -nocrl -certfile "$postgres_ca" -out /dev/null

remote() {
    local server=$1 argument command=
    shift
    for argument in "$@"; do
        command+=" '${argument//\'/\'\\\'\'}'"
    done
    ssh -o BatchMode=yes -o ConnectTimeout=15 "$DEPLOY_SSH_USER@$server" "$command"
}

prepare() {
    local server=$1
    echo "Preparing $server"
    remote "$server" sh -c '
        set -eu
        cd "$1"
        test -r .env || { echo "$PWD/.env is missing or unreadable" >&2; exit 1; }
        umask 077
        cat > .docker-compose.prod.yml.next
    ' sh "$APP_DIR" < "$compose_file"

    remote "$server" sh -c '
        set -eu
        cd "$1"
        ca=$(mktemp .postgres-ca.XXXXXX)
        trap '\''rm -f "$ca"'\'' EXIT
        cat > "$ca"
        chmod 0644 "$ca"
        mv -f "$ca" selectel-postgres-ca.pem
    ' sh "$APP_DIR" < "$postgres_ca"

    printf '%s\n' "$REGISTRY_PASSWORD" |
        remote "$server" docker login "$REGISTRY_URL" --username "$REGISTRY_USERNAME" --password-stdin

    remote "$server" bash -s -- "$APP_DIR" "$APP_IMAGE" <<'REMOTE'
set -euo pipefail
cd "$1"
export APP_IMAGE=$2
compose=(docker compose -p data-storage --env-file .env -f .docker-compose.prod.yml.next)
"${compose[@]}" config --quiet
"${compose[@]}" pull app
REMOTE
}

prepare "$SERVER_1_IP"
prepare "$SERVER_2_IP"

echo "Running database migrations on $SERVER_1_IP"
remote "$SERVER_1_IP" bash -s -- "$APP_DIR" "$APP_IMAGE" <<'REMOTE'
set -euo pipefail
cd "$1"
export APP_IMAGE=$2
docker compose -p data-storage --env-file .env -f .docker-compose.prod.yml.next run --rm --no-deps app migrate
REMOTE

for server in "$SERVER_1_IP" "$SERVER_2_IP"; do
    echo "Updating $server"
    remote "$server" bash -s -- "$APP_DIR" "$APP_IMAGE" <<'REMOTE'
set -euo pipefail
cd "$1"
export APP_IMAGE=$2
compose=(docker compose -p data-storage --env-file .env -f .docker-compose.prod.yml.next)
if ! "${compose[@]}" up -d --no-deps --wait --wait-timeout 120 app; then
    "${compose[@]}" ps --all app >&2
    exit 1
fi

env_file=$(mktemp .env.XXXXXX)
trap 'rm -f "$env_file"' EXIT
awk -v image="$APP_IMAGE" '
    /^APP_IMAGE=/ { next }
    { print }
    END { print "APP_IMAGE=" image }
' .env > "$env_file"
mv -f .docker-compose.prod.yml.next docker-compose.prod.yml
mv -f "$env_file" .env
REMOTE
done
