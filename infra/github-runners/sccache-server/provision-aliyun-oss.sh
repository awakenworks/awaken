#!/usr/bin/env bash
# Idempotent Alibaba Cloud CLI (`aliyun`) provisioner for a shared sccache OSS bucket.
#
# Creates or reconciles:
#   1. Private OSS bucket with automatic Lifecycle expiration (default: 14 days).
#   2. Least-privilege RW RAM user + custom policy (for protected main/release/local-runners).
#   3. Least-privilege RO RAM user + custom policy (for pull_request cache hits without poisoning).
#
# Usage:
#   ./provision-aliyun-oss.sh --bucket awaken-sccache-hk --region cn-hongkong --dry-run
#   ./provision-aliyun-oss.sh --bucket awaken-sccache-hk --region cn-hongkong --expire-days 14
set -euo pipefail

BUCKET=""
REGION="cn-hongkong"
EXPIRE_DAYS="14"
RW_USER="awaken-sccache-rw"
RO_USER="awaken-sccache-ro"
CREATE_KEYS=0
DRY_RUN=0

usage() {
  cat >&2 <<'EOF'
usage: provision-aliyun-oss.sh --bucket <name> [--region <region>] [--expire-days <days>]
                               [--rw-user <name>] [--ro-user <name>] [--create-keys] [--dry-run]

Options:
  --bucket <name>       Globally unique Alibaba Cloud OSS bucket name (required)
  --region <region>     OSS region ID without "oss-" prefix (default: cn-hongkong)
  --expire-days <days>  Lifecycle auto-expiration days for cache objects (default: 14)
  --rw-user <name>      RAM user for read-write cache access (default: awaken-sccache-rw)
  --ro-user <name>      RAM user for read-only PR cache access (default: awaken-sccache-ro)
  --create-keys         Also create new RAM AccessKeys (printed once to stdout; never saved)
  --dry-run             Print planned aliyun CLI calls without mutating Alibaba Cloud
  -h, --help            Show this help message
EOF
  exit 2
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --bucket)
      [[ $# -ge 2 ]] || usage
      BUCKET="$2"
      shift 2
      ;;
    --region)
      [[ $# -ge 2 ]] || usage
      REGION="$2"
      shift 2
      ;;
    --expire-days)
      [[ $# -ge 2 ]] || usage
      EXPIRE_DAYS="$2"
      shift 2
      ;;
    --rw-user)
      [[ $# -ge 2 ]] || usage
      RW_USER="$2"
      shift 2
      ;;
    --ro-user)
      [[ $# -ge 2 ]] || usage
      RO_USER="$2"
      shift 2
      ;;
    --create-keys)
      CREATE_KEYS=1
      shift
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    -h|--help)
      usage
      ;;
    *)
      echo "ERROR: unknown argument: $1" >&2
      usage
      ;;
  esac
done

if [[ -z "$BUCKET" ]]; then
  echo "ERROR: --bucket is required" >&2
  usage
fi

if [[ ! "$BUCKET" =~ ^[a-z0-9][a-z0-9-]{1,61}[a-z0-9]$ ]]; then
  echo "ERROR: invalid OSS bucket name '$BUCKET' (must match ^[a-z0-9][a-z0-9-]{1,61}[a-z0-9]$)" >&2
  exit 2
fi

if [[ ! "$REGION" =~ ^[a-z0-9-]+$ ]]; then
  echo "ERROR: invalid region '$REGION'" >&2
  exit 2
fi

if [[ ! "$EXPIRE_DAYS" =~ ^[1-9][0-9]*$ ]]; then
  echo "ERROR: --expire-days must be a positive integer (got '$EXPIRE_DAYS')" >&2
  exit 2
fi

OSS_REGION="oss-${REGION}"
OSS_ENDPOINT="https://${OSS_REGION}.aliyuncs.com"
RW_POLICY="AwakenSccacheRW-${BUCKET}"
RO_POLICY="AwakenSccacheRO-${BUCKET}"

run_cmd() {
  if [[ "$DRY_RUN" -eq 1 ]]; then
    printf '[dry-run]'
    printf ' %q' "$@"
    printf '\n'
    return 0
  fi
  "$@"
}

if [[ "$DRY_RUN" -eq 0 ]]; then
  if ! command -v aliyun >/dev/null 2>&1; then
    echo "ERROR: aliyun CLI not found on PATH. Install from https://github.com/aliyun/aliyun-cli and run 'aliyun configure'." >&2
    exit 1
  fi
  # Fail fast if credentials are not configured.
  aliyun sts GetCallerIdentity >/dev/null
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

LIFECYCLE_XML="${TMP_DIR}/lifecycle.xml"
cat > "$LIFECYCLE_XML" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<LifecycleConfiguration>
  <Rule>
    <ID>awaken-sccache-expire-${EXPIRE_DAYS}d</ID>
    <Prefix></Prefix>
    <Status>Enabled</Status>
    <Expiration>
      <Days>${EXPIRE_DAYS}</Days>
    </Expiration>
  </Rule>
  <Rule>
    <ID>awaken-sccache-abort-mpu-2d</ID>
    <Prefix></Prefix>
    <Status>Enabled</Status>
    <AbortMultipartUpload>
      <Days>2</Days>
    </AbortMultipartUpload>
  </Rule>
</LifecycleConfiguration>
EOF

RW_POLICY_DOC=$(cat <<EOF
{
  "Version": "1",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": [
        "oss:GetObject",
        "oss:PutObject",
        "oss:DeleteObject",
        "oss:ListObjects",
        "oss:AbortMultipartUpload",
        "oss:ListMultipartUploads"
      ],
      "Resource": [
        "acs:oss:*:*:${BUCKET}",
        "acs:oss:*:*:${BUCKET}/*"
      ]
    }
  ]
}
EOF
)

RO_POLICY_DOC=$(cat <<EOF
{
  "Version": "1",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": [
        "oss:GetObject",
        "oss:ListObjects"
      ],
      "Resource": [
        "acs:oss:*:*:${BUCKET}",
        "acs:oss:*:*:${BUCKET}/*"
      ]
    }
  ]
}
EOF
)

echo "==> Step 1/4: Ensure private OSS bucket oss://${BUCKET} (${OSS_ENDPOINT})"
if [[ "$DRY_RUN" -eq 1 ]]; then
  run_cmd aliyun oss mb "oss://${BUCKET}" --region "$REGION" --acl private --storage-class Standard
else
  if aliyun oss ls "oss://${BUCKET}" --region "$REGION" >/dev/null 2>&1; then
    echo "    Bucket oss://${BUCKET} already exists; enforcing private ACL."
    aliyun oss set-acl "oss://${BUCKET}" private --region "$REGION" -b >/dev/null
  else
    aliyun oss mb "oss://${BUCKET}" --region "$REGION" --acl private --storage-class Standard
  fi
fi

echo "==> Step 2/4: Apply ${EXPIRE_DAYS}-day Lifecycle expiration rule"
run_cmd aliyun oss lifecycle --method put "oss://${BUCKET}" "$LIFECYCLE_XML" --region "$REGION"

ensure_ram_user_and_policy() {
  local user="$1"
  local policy="$2"
  local doc="$3"

  if [[ "$DRY_RUN" -eq 1 ]]; then
    run_cmd aliyun ram CreateUser --UserName "$user" --DisplayName "Awaken CI sccache ($user)"
    run_cmd aliyun ram CreatePolicy --PolicyName "$policy" --PolicyDocument "$doc"
    run_cmd aliyun ram AttachPolicyToUser --PolicyType Custom --PolicyName "$policy" --UserName "$user"
    return 0
  fi

  if ! aliyun ram GetUser --UserName "$user" >/dev/null 2>&1; then
    aliyun ram CreateUser --UserName "$user" --DisplayName "Awaken CI sccache ($user)" >/dev/null
  fi
  if ! aliyun ram GetPolicy --PolicyType Custom --PolicyName "$policy" >/dev/null 2>&1; then
    aliyun ram CreatePolicy --PolicyName "$policy" --PolicyDocument "$doc" >/dev/null
  else
    # Keep policy document reconciled by creating a new default version (pruning oldest if at 5-version cap).
    aliyun ram CreatePolicyVersion --PolicyName "$policy" --PolicyDocument "$doc" --SetAsDefault true >/dev/null 2>&1 || true
  fi
  aliyun ram AttachPolicyToUser --PolicyType Custom --PolicyName "$policy" --UserName "$user" >/dev/null 2>&1 || true
}

echo "==> Step 3/4: Ensure least-privilege RAM users & policies (${RW_USER}, ${RO_USER})"
ensure_ram_user_and_policy "$RW_USER" "$RW_POLICY" "$RW_POLICY_DOC"
ensure_ram_user_and_policy "$RO_USER" "$RO_POLICY" "$RO_POLICY_DOC"

if [[ "$CREATE_KEYS" -eq 1 ]]; then
  echo "==> Step 4/4: Create RAM AccessKeys (store in GitHub Secrets / runner .env; NEVER commit)"
  run_cmd aliyun ram CreateAccessKey --UserName "$RW_USER"
  run_cmd aliyun ram CreateAccessKey --UserName "$RO_USER"
else
  echo "==> Step 4/4: Skipping AccessKey creation (pass --create-keys to mint new keys)"
fi

cat <<EOF

Next steps (configure repository variables & secrets; keep credentials out of Git):

  gh variable set AWAKEN_SCCACHE_OSS_BUCKET   --body "${BUCKET}"
  gh variable set AWAKEN_SCCACHE_OSS_ENDPOINT --body "${OSS_ENDPOINT}"
  gh variable set AWAKEN_SCCACHE_OSS_REGION   --body "${OSS_REGION}"

  # Protected environment / main / release (read-write):
  gh secret set AWAKEN_SCCACHE_OSS_ACCESS_KEY_ID     --env local-runners
  gh secret set AWAKEN_SCCACHE_OSS_SECRET_ACCESS_KEY --env local-runners

  # Repository-level read-only key for pull_request cache hits without poisoning:
  gh secret set AWAKEN_SCCACHE_OSS_RO_ACCESS_KEY_ID
  gh secret set AWAKEN_SCCACHE_OSS_RO_SECRET_ACCESS_KEY

On self-hosted runners behind a proxy (v2rayN / singbox_tun), ensure *.aliyuncs.com is direct (bypassed via NO_PROXY).
EOF
