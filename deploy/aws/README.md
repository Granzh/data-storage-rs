# Deploy to AWS

Terraform in this directory builds an IPv4 VPC in two AZs. An internet-facing HTTPS ALB sends traffic to two identical Amazon Linux 2023 EC2 instances on private subnets. Only the ALB security group can reach app port 3000; only the app security group can reach PostgreSQL port 5432. RDS PostgreSQL is private and Multi-AZ (one writable primary and a failover standby). RDS subnet routes have no internet route. A NAT gateway per AZ provides EC2 HTTPS egress for package and CA downloads, ECR, Secrets Manager, and Systems Manager. A regional S3 gateway endpoint handles private subnet S3 traffic, including ECR image layers. Browsers use the normal regional AWS S3 endpoint, not the gateway endpoint, ALB, or a rewritten URL.

The stack is intended for the commercial AWS partition. It assumes an existing ECR repository and delegates DNS, certificates, and secret values to the operator. It does not set up log retention, alerting, automatic instance replacement, or automated database application-user rotation. Set up monitoring for ALB healthy targets, app failures, RDS storage/replication/backups, and spend before opening production traffic.

## Prerequisites

- AWS account, two supported AZs in the deployment region, service quotas (including two Elastic IPs), and a Terraform identity allowed to manage these resources and pass the EC2 role. NAT, ALB, RDS Multi-AZ, EC2, endpoints as applicable, and storage can incur charges.
- Public hostname and a validated ACM certificate for it **in that region**. Obtain DNS control before deployment.
- AWS CLI v2, Session Manager plugin, Docker (with Buildx), Terraform 1.11+, `psql`, Python 3 and a trusted Linux workstation with host-network Docker for the database commands below. The operator needs ECR pull/push as appropriate, narrowly scoped SSM session/command access to the app instances, target registration privileges, and read access to the database secrets needed for setup. Treat interactive SSM and Run Command access to these hosts as privileged.
- An existing private ECR repository in the same account and region, and a `linux/amd64` image pinned by digest. Keep earlier digests available for rollback.
- A separately managed Secrets Manager secret for the app role, using the default Secrets Manager encryption key. Its value must be JSON with `username` (`storage_runtime` below) and `password`. Also create a separate operator-only migration secret for `storage_migrator` in the same format. Create both values through your secret-management workflow, not Terraform, source control, command-line arguments, or terminal history. RDS creates and manages the administrator secret.
- An encrypted, access-controlled, versioned remote Terraform state backend with locking. Create it separately; do not use the upload bucket for state. For S3-backed state, add an uncommitted `deploy/aws/backend.tf`:

  ```hcl
  terraform {
    backend "s3" {}
  }
  ```

  Put `bucket`, `key`, `region`, `encrypt = true`, and `use_lockfile = true` in `deploy/aws/production.tfbackend`. Use the AWS credential chain, not inline backend credentials.

## Publish and configure

These commands are for an authorized operator, not part of local validation. Use a Docker credential helper or a temporary Docker config for ECR login.

```sh
export AWS_REGION=us-west-2 AWS_DEFAULT_REGION=us-west-2
ACCOUNT=$(aws sts get-caller-identity --query Account --output text)
REGISTRY="$ACCOUNT.dkr.ecr.$AWS_REGION.amazonaws.com"
REPO=data-storage
TAG=$(git rev-parse --short HEAD)
aws ecr get-login-password | docker login --username AWS --password-stdin "$REGISTRY"
docker buildx build --platform linux/amd64 --tag "$REGISTRY/$REPO:$TAG" --push .
DIGEST=$(aws ecr describe-images --repository-name "$REPO" --image-ids imageTag="$TAG" \
  --query 'imageDetails[0].imageDigest' --output text)
IMAGE="$REGISTRY/$REPO@$DIGEST"
```

Copy `example.tfvars.example` to `production.tfvars`, replace all example inputs, and leave `enable_traffic = false` for initial deployment. Review the plan before applying it via your deployment controls:

```sh
terraform -chdir=deploy/aws init -backend-config=production.tfbackend
terraform -chdir=deploy/aws plan -var-file=production.tfvars -out=production.tfplan
# An authorized operator applies the reviewed plan separately.
```

Use `alb_dns_name` and `alb_zone_id` for a Route 53 alias A record; for a non-apex name on another DNS provider, use a CNAME to `alb_dns_name`. The ALB listens on 443 only. ALB request logging is off: share tokens are in request paths, and storage URLs are bearer credentials. Don't enable edge logging that captures these values. TLS terminates at the ALB; targets receive HTTP on the private network. PostgreSQL connections verify the RDS hostname and trust chain.

Terraform passes resource identifiers and non-secret configuration via instance user data. At runtime systemd uses the instance role to pull the digest from ECR and read the current app credential from one Secrets Manager ARN. The role cannot read the administrator or migration secret. It can list only the dedicated bucket (needed for a missing object's HEAD to return 404), manipulate objects only under `uploads/`, and pull only the configured ECR repository. The authorization-token API does not support repository scoping. The container uses host networking for IMDSv2 with hop limit 1; use dedicated instances and run only trusted code there. Root and Docker administrators can inspect the DB environment; the host file holding it is root-only under `/run`. Rotate the app DB password with a staged credential change and restart both instances in sequence; updating the secret alone does not reconfigure a running process.

The bucket is private, encrypted, and intentionally unversioned for cleanup. CORS permits PUT only from `https://<domain>`, with the two headers required by the app. The bucket policy denies non-TLS requests and PUTs to `uploads/` without `If-None-Match: *`. Do not add a blanket object expiry rule: ready and pending objects share that prefix.

## Bootstrap PostgreSQL and deploy schema

After initial provisioning, open an SSM port forward in one terminal. Keep it open for the SQL and Docker commands below (run those in a separate terminal). There is no public database port or SSH ingress.

```sh
DB_HOST=$(terraform -chdir=deploy/aws output -raw db_host)
INSTANCE=$(terraform -chdir=deploy/aws output -json app_instance_ids | python3 -c 'import json,sys; print(json.load(sys.stdin)["0"])')
aws ssm start-session --target "$INSTANCE" \
  --document-name AWS-StartPortForwardingSessionToRemoteHost \
  --parameters "host=$DB_HOST,portNumber=5432,localPortNumber=15432"
```

Set `DB_HOST` in the second terminal as above, and download the RDS trust bundle:

```sh
export RDS_CA_FILE="$(mktemp -d)/rds-ca.pem"
curl -fsS https://truststore.pki.rds.amazonaws.com/global/global-bundle.pem -o "$RDS_CA_FILE"
chmod 0644 "$RDS_CA_FILE"
export PGHOST="$DB_HOST" PGHOSTADDR=127.0.0.1 PGPORT=15432 PGDATABASE=storage
export PGSSLMODE=verify-full PGSSLROOTCERT="$RDS_CA_FILE"
psql -U storage_admin -W
```

Use the password from the `db_admin_secret_arn` output's secret. In `psql`, create separate roles and use the `\password` prompts to set the corresponding passwords from Secrets Manager; do not paste passwords into SQL statements:

```sql
CREATE ROLE storage_migrator LOGIN;
CREATE ROLE storage_runtime LOGIN;
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE, CREATE ON SCHEMA public TO storage_migrator;
GRANT USAGE ON SCHEMA public TO storage_runtime;
\password storage_migrator
\password storage_runtime
\q
```

In the operator shell, set `MIGRATION_SECRET_ARN` to the operator-only ARN and `IMAGE` to the release digest above. Run the new release's migrations **once** and create the first application account. The account command prompts twice for its own password, unrelated to PostgreSQL credentials.

```sh
bash deploy/aws/db-command.sh "$DB_HOST" "$MIGRATION_SECRET_ARN" "$IMAGE" migrate
bash deploy/aws/db-command.sh "$DB_HOST" "$MIGRATION_SECRET_ARN" "$IMAGE" create-user firstowner
psql -U storage_migrator -W
```

Grant only the runtime operations the app needs; seed-user creation is an operator operation. Review new migrations for changes to grants:

```sql
GRANT SELECT ON users TO storage_runtime;
GRANT SELECT, INSERT, DELETE ON sessions TO storage_runtime;
GRANT SELECT, INSERT, UPDATE ON files TO storage_runtime;
GRANT USAGE ON SEQUENCE files_id_seq TO storage_runtime;
\q
```

Check each instance via Session Manager (`sudo systemctl status data-storage`, `sudo journalctl -u data-storage`, `curl -fsS http://127.0.0.1:3000/healthz`). Enable traffic with `enable_traffic = true` in the reviewed Terraform configuration and wait for both targets to become healthy. `/healthz` is a liveness check only: also sign in and exercise storage. No migrations run from the application startup path.

## Roll out and roll back

Publish the next immutable digest. Inspect database changes for compatibility with both the currently running and new image. Run the new image's migration command through the dedicated tunnel before either restart. Use an expand/contract migration or a maintenance window for changes that cannot coexist across versions.

Update only `container_image` in Terraform and review that the release plan updates the SSM parameter without replacing either EC2 instance. The EC2 service reads the parameter only on start. In steady state Terraform owns both registrations; do not run Terraform while targets are intentionally deregistered for this procedure.

For each instance, one at a time, set `TARGET` to its instance ID and `TG` to the `target_group_arn` output:

```sh
aws elbv2 deregister-targets --target-group-arn "$TG" --targets Id="$TARGET",Port=3000
aws elbv2 wait target-deregistered --target-group-arn "$TG" --targets Id="$TARGET",Port=3000
aws ssm start-session --target "$TARGET"
# In the session: sudo systemctl restart data-storage
# Verify: curl -fsS http://127.0.0.1:3000/healthz
# Verify: sudo docker inspect --format '{{.Config.Image}}' data-storage
# Exit the session.
aws elbv2 register-targets --target-group-arn "$TG" --targets Id="$TARGET",Port=3000
aws elbv2 wait target-in-service --target-group-arn "$TG" --targets Id="$TARGET",Port=3000
```

Check that the *other* target remains healthy before draining, and run a functional smoke test before rolling the second target. Do not change the ECR repository, AMI, instance type, domain or bootstrap inputs as part of a digest-only rollout. Infrastructure changes may replace instances; plan those individually. The AMI is automatically selected on creation, but a newer AMI parameter does not replace existing instances; patch or deliberately replace them one at a time.

For rollback, restore the previous digest in Terraform/SSM and repeat the drain/restart/register sequence. Do not roll the app back against a schema it cannot use. Database rollback is a separate, planned recovery operation (for example restore a snapshot into a separate instance and reconcile writes); it is not performed by the application or Terraform. RDS deletion protection and final snapshots are enabled. Do not bypass them to roll back a release.

## Verify application failover

Use a test account and harmless file. First ensure both targets are healthy. Temporarily drain B using the commands above so requests go to A. Sign in at `https://<domain>` and, in browser DevTools, temporarily block `*/api/uploads/*/complete`. Upload a file; allow the direct PUT to succeed and the completion to fail. Re-register B and wait until it is healthy. Stop `data-storage` on A via SSM (`sudo systemctl stop data-storage`), then wait for A to be marked unhealthy. Unblock completion and click **Retry completion** in the same browser tab. The session and upload should survive, with no second PUT. Open the share link, compare the downloaded bytes with the original, revoke it, and verify the application link returns 404 without another signed redirect. Restart A and wait for both targets to be healthy again.

Use `aws elbv2 describe-target-health --target-group-arn "$TG"` and `sudo journalctl -u data-storage` on each instance to confirm which handled the requests. App logs contain route templates, not share tokens. This tests application failover, not forced RDS failover; separately schedule an RDS failover exercise and allow for brief connection errors while the endpoint moves.

## Local Terraform checks and state

```sh
terraform fmt -check -recursive deploy/aws
terraform -chdir=deploy/aws init -backend=false
terraform -chdir=deploy/aws validate
bash -n deploy/aws/db-command.sh
```

`init -backend=false` needs network access to download the provider but not AWS credentials. `validate` checks Terraform syntax and provider schemas; it does not prove quotas, permissions, ACM coverage, networking, or package and image availability. A real deployment needs an authenticated plan review and end-to-end testing.

State contains resource IDs, endpoints, IAM policies, the ECR digest, the secret **ARNs**, and infrastructure configuration (including non-secret EC2 user data if retained by tooling); plans can include the same. This configuration does not fetch secret values into Terraform. RDS manages the admin password outside state. Do not introduce secret data sources, plaintext passwords, or signed URLs into Terraform inputs, outputs, or user data. Protect state, plans, and backups anyway. Do not commit local backend config, `.tfvars`, plans, state, or credentials. Commit `.terraform.lock.hcl`.
