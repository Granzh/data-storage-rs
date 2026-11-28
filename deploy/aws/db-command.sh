#!/usr/bin/env bash
# Run on a trusted Linux deployment workstation with a live SSM port forward.
set -euo pipefail
set +x

if [[ $# -lt 4 || ( $4 != migrate && $4 != create-user ) ]]; then
  echo "Usage: $0 DB_HOST DB_SECRET_ARN IMAGE migrate|create-user [username]" >&2
  exit 2
fi
db_host=$1
secret_arn=$2
image=$3
shift 3
port=${DB_TUNNEL_PORT:-15432}
ca=$(realpath "${RDS_CA_FILE:-rds-ca.pem}")
export AWS_PAGER=""

DATABASE_URL=$(aws secretsmanager get-secret-value --secret-id "$secret_arn" \
  --query SecretString --output text | python3 -c '
import json, sys, urllib.parse
secret = json.load(sys.stdin)
user, password = [urllib.parse.quote(secret[key], safe="") for key in ("username", "password")]
host, port = sys.argv[1:]
print(f"postgresql://{user}:{password}@{host}:{port}/storage?sslmode=verify-full&sslrootcert=/rds-ca.pem")
' "$db_host" "$port")
export DATABASE_URL
# Only the database hostname is mapped to the tunnel; TLS still checks the
# real RDS name. Only the operator's credentials may read the migration secret.
exec docker run --rm -it --network host --add-host "$db_host:127.0.0.1" \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  --env DATABASE_URL --mount "type=bind,src=$ca,dst=/rds-ca.pem,readonly" \
  "$image" "$@"
