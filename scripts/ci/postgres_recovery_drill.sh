#!/usr/bin/env bash
# Physical PostgreSQL point-in-time recovery plus immutable-object restore.
#
# This script deliberately reuses the PostgreSQL and MinIO substrates owned by
# pg_tests.sh. It creates no application repository, recovery state machine, or
# second test manifest: the restored database row and content digest are the
# only oracle, and check-all remains the sole release orchestrator.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/_postgres_recovery_root.sh"

case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*)
    # Docker's container paths are data. Host bind paths are converted once
    # below; Git Bash must not turn /bin/sh or /recovery into host paths.
    docker() { MSYS2_ARG_CONV_EXCL='*' command docker "$@"; }
    ;;
esac

valid_lsn() {
  [[ "$1" =~ ^[0-9A-F]+/[0-9A-F]+$ ]]
}

# Every oracle comparison names itself: a bare `test` under `set -e` ends the
# drill with status 1 and no cause, which hides which recovery rule broke.
expect_equal() {
  local label=$1 expected=$2 actual=$3
  [ "$actual" = "$expected" ] && return 0
  echo "recovery drill: $label: expected '$expected', got '$actual'" >&2
  if [ -n "${RESTORE_CONTAINER:-}" ] \
    && docker inspect "$RESTORE_CONTAINER" >/dev/null 2>&1; then
    docker logs "$RESTORE_CONTAINER" >&2 2>&1 || true
  fi
  return 1
}

wait_for_restore_promotion() {
  local container=$1 recovering
  # Hot standby can serve read-only queries before reaching the recovery target.
  for _ in $(seq 1 120); do
    if recovering=$(docker exec "$container" psql -U postgres -d awaken -tAc \
      'SELECT pg_is_in_recovery()' 2>/dev/null | tr -d '[:space:]') \
      && [ "$recovering" = f ]; then
      return 0
    fi
    sleep 1
  done
  return 1
}

self_test_promotion() (
  local attempt=0 promote=1
  docker() {
    case "$attempt:$promote" in
      0:*) printf ' f\n'; return 73 ;;
      2:*) printf '\n' ;;
      3:1) printf ' f\n' ;;
      *) printf ' t\n' ;;
    esac
  }
  sleep() { attempt=$((attempt + 1)); }

  # C1 probe exits successfully, C2 exact normalized false, C3 budget remains.
  # R1 C1+C2 => ready. R2 nonzero with false, true or empty => keep polling.
  # R3 no successful false within the budget => refuse before recovery reads.
  wait_for_restore_promotion fixture
  expect_equal 'first successful promotion probe' 3 "$attempt"
  attempt=0
  promote=0
  if wait_for_restore_promotion fixture; then
    echo 'recovery drill: an unpromoted fixture was admitted' >&2
    return 1
  fi
  expect_equal 'exhausted promotion budget' 120 "$attempt"
)

self_test() {
  # Cause/effect graph: C1 a syntactically valid PostgreSQL LSN is supplied;
  # C2 a malformed/empty/shell-shaped value is supplied. Effects: E1 only C1
  # may enter recovery_target_lsn; E2 every C2 partition fails before a config
  # file or container is touched. Decision rules R1=C1=>E1; R2=C2=>E2.
  valid_lsn '0/16B6C50'
  valid_lsn 'A/0'
  ! valid_lsn ''
  ! valid_lsn '0/16b6c50'
  ! valid_lsn "0/1'\nshared_preload_libraries='bad"
  # C3 equal values pass silently; C4 a mismatch fails and names the rule.
  expect_equal self-test same same
  local refused
  refused=$(expect_equal self-test-rule want got 2>&1) && return 1
  [[ "$refused" == *"self-test-rule: expected 'want', got 'got'"* ]]
  self_test_promotion
  python3 "$(dirname "${BASH_SOURCE[0]}")/test_postgres_recovery_root.py"
}

if [ "${1:-}" = "--self-test" ]; then
  self_test
  exit $?
fi

if [ "$#" -ne 3 ]; then
  echo "usage: postgres_recovery_drill.sh <postgres-container> <minio-container> <minio-mc-image>" >&2
  exit 2
fi

PRIMARY_CONTAINER=$1
OBJECT_CONTAINER=$2
MC_IMAGE=$3
RECOVERY_ROOT=${AWAKEN_RECOVERY_ROOT:-}
RECOVERY_PARENT=$(postgres_recovery_parent) || exit 2
POSTGRES_IMAGE=${AWAKEN_RECOVERY_POSTGRES_IMAGE:-postgres:16-alpine}
RESTORE_CONTAINER="awaken-ci-pg-restore-$$"
HOST_UID=$(id -u)
HOST_GID=$(id -g)

if ! valid_recovery_root "$RECOVERY_ROOT" \
  || [ ! -d "$RECOVERY_ROOT/base" ] || [ -L "$RECOVERY_ROOT/base" ] \
  || [ ! -d "$RECOVERY_ROOT/wal" ] || [ -L "$RECOVERY_ROOT/wal" ]; then
  echo "AWAKEN_RECOVERY_ROOT must name the exact pg_tests-owned recovery directory" >&2
  exit 2
fi

RECOVERY_MOUNT_ROOT=$(postgres_recovery_mount_root "$RECOVERY_ROOT") || exit 2

cleanup() {
  docker rm -f -v "$RESTORE_CONTAINER" >/dev/null 2>&1 || true
  # pg_basebackup and archive_command write as the container's postgres uid.
  # Return ownership of this exact disposable mount to pg_tests.sh so its
  # already-owned cleanup can remove the directory on every failure path.
  docker run --rm --user 0 -v "$RECOVERY_MOUNT_ROOT:/recovery" \
    --entrypoint chown "$POSTGRES_IMAGE" -R "$HOST_UID:$HOST_GID" /recovery \
    >/dev/null 2>&1 || true
}
trap cleanup EXIT

insert_probe() {
  local operation_id=$1
  # psql performs variable substitution for scripts read from stdin. It does
  # not substitute variables in a -c argument, so keeping this as the one
  # insertion path also prevents the three recovery phases from drifting.
  docker exec -i "$PRIMARY_CONTAINER" psql -v ON_ERROR_STOP=1 -U postgres -d awaken \
    -v operation_id="$operation_id" -v object_key="$CONTENT_KEY" \
    -v object_sha256="$CONTENT_SHA256" <<'SQL' >/dev/null
INSERT INTO reliability_recovery_probe
VALUES (:'operation_id', :'object_key', :'object_sha256');
SQL
}

CONTENT_FILE="$RECOVERY_ROOT/content-before-target.txt"
RESTORED_CONTENT="$RECOVERY_ROOT/restored-content.txt"
MANIFEST="$RECOVERY_ROOT/backup-manifest.txt"
BUNDLE="$RECOVERY_ROOT/awaken-recovery.tgz"
DOWNLOADED="$RECOVERY_ROOT/downloaded-awaken-recovery.tgz"
printf 'awaken immutable recovery content\n' >"$CONTENT_FILE"
CONTENT_SHA256=$(sha256sum "$CONTENT_FILE" | awk '{print $1}')
CONTENT_KEY="reliability-recovery/sha256/$CONTENT_SHA256"

# Object cause/effect rule O1: the referenced immutable object is copied into a
# distinct restore bucket before database recovery. A superset is acceptable;
# a missing or digest-mismatched referenced object is not.
docker run --rm --network "container:$OBJECT_CONTAINER" \
  -e CONTENT_KEY="$CONTENT_KEY" -v "$RECOVERY_MOUNT_ROOT:/recovery" \
  --entrypoint /bin/sh "$MC_IMAGE" -ec '
    mc alias set source http://127.0.0.1:9000 minioadmin minioadmin >/dev/null
    mc mb --ignore-existing source/awaken-blobs >/dev/null
    mc mb --ignore-existing source/awaken-blobs-restored >/dev/null
    mc cp /recovery/content-before-target.txt "source/awaken-blobs/$CONTENT_KEY" >/dev/null
    mc mirror --overwrite source/awaken-blobs source/awaken-blobs-restored >/dev/null
  '

docker exec "$PRIMARY_CONTAINER" psql -v ON_ERROR_STOP=1 -U postgres -d awaken -c \
  'DROP TABLE IF EXISTS reliability_recovery_probe; CREATE TABLE reliability_recovery_probe (
     operation_id text PRIMARY KEY,
     object_key text NOT NULL,
     object_sha256 text NOT NULL
   );' >/dev/null
insert_probe base

# The base backup starts from the same live PostgreSQL authority used by every
# preceding backend test. WAL is archived separately so recovery can stop at a
# later committed operation rather than merely reopening a copied data dir.
docker exec -u postgres "$PRIMARY_CONTAINER" \
  pg_basebackup -D /recovery-base -X none --checkpoint=fast

insert_probe at-target
TARGET_LSN=$(docker exec "$PRIMARY_CONTAINER" psql -U postgres -d awaken -tAc \
  'SELECT pg_current_wal_lsn()' | tr -d '[:space:]')
valid_lsn "$TARGET_LSN" || { echo "invalid recovery target LSN: $TARGET_LSN" >&2; exit 1; }
TARGET_SEGMENT=$(docker exec "$PRIMARY_CONTAINER" psql -U postgres -d awaken -tAc \
  'SELECT pg_walfile_name(pg_switch_wal())' | tr -d '[:space:]')
for _ in $(seq 1 120); do
  [ -f "$RECOVERY_ROOT/wal/$TARGET_SEGMENT" ] && break
  sleep 1
done
[ -f "$RECOVERY_ROOT/wal/$TARGET_SEGMENT" ] \
  || { echo "target WAL segment was not archived: $TARGET_SEGMENT" >&2; exit 1; }

insert_probe after-target
AFTER_SEGMENT=$(docker exec "$PRIMARY_CONTAINER" psql -U postgres -d awaken -tAc \
  'SELECT pg_walfile_name(pg_switch_wal())' | tr -d '[:space:]')
for _ in $(seq 1 120); do
  [ -f "$RECOVERY_ROOT/wal/$AFTER_SEGMENT" ] && break
  sleep 1
done
[ -f "$RECOVERY_ROOT/wal/$AFTER_SEGMENT" ] \
  || { echo "post-target WAL segment was not archived: $AFTER_SEGMENT" >&2; exit 1; }

cat >"$MANIFEST" <<EOF
format=awaken-postgres-recovery-v1
recovery_target_lsn=$TARGET_LSN
object_key=$CONTENT_KEY
object_sha256=$CONTENT_SHA256
EOF
# Read the postgres-owned 0700/0600 backup from a root process in the already
# pinned PostgreSQL image. The database files never need weakened permissions.
docker run --rm --user 0 -v "$RECOVERY_MOUNT_ROOT:/recovery" \
  --entrypoint tar "$POSTGRES_IMAGE" \
  -C /recovery -czf /recovery/awaken-recovery.tgz base wal backup-manifest.txt
BUNDLE_SHA256=$(sha256sum "$BUNDLE" | awk '{print $1}')

# The backup crosses the real S3-compatible API before restore. Downloading to
# a distinct path and comparing its digest rejects partial/corrupt transfer.
docker run --rm --network "container:$OBJECT_CONTAINER" \
  -v "$RECOVERY_MOUNT_ROOT:/recovery" --entrypoint /bin/sh "$MC_IMAGE" -ec '
    mc alias set source http://127.0.0.1:9000 minioadmin minioadmin >/dev/null
    mc mb --ignore-existing source/awaken-recovery >/dev/null
    mc cp /recovery/awaken-recovery.tgz source/awaken-recovery/awaken-recovery.tgz >/dev/null
    mc cp source/awaken-recovery/awaken-recovery.tgz \
      /recovery/downloaded-awaken-recovery.tgz >/dev/null
  '
expect_equal "downloaded bundle digest" "$BUNDLE_SHA256" \
  "$(sha256sum "$DOWNLOADED" | awk '{print $1}')"

mkdir -p "$RECOVERY_ROOT/restore"
tar -C "$RECOVERY_ROOT/restore" -xzf "$DOWNLOADED"
expect_equal "manifest recovery target" "$TARGET_LSN" \
  "$(sed -n 's/^recovery_target_lsn=//p' "$RECOVERY_ROOT/restore/backup-manifest.txt")"
docker run --rm --user 0 \
  -v "$RECOVERY_MOUNT_ROOT/restore/base:/data" \
  -v "$RECOVERY_MOUNT_ROOT/restore/wal:/wal-archive" \
  --entrypoint /bin/sh "$POSTGRES_IMAGE" -ec \
  "touch /data/recovery.signal
   printf '%s\n' \"restore_command = 'cp /wal-archive/%f %p'\" >>/data/postgresql.auto.conf
   printf '%s\n' \"recovery_target_lsn = '$TARGET_LSN'\" >>/data/postgresql.auto.conf
   printf '%s\n' \"recovery_target_action = 'promote'\" >>/data/postgresql.auto.conf
   chown -R postgres:postgres /data /wal-archive"

docker run -d --name "$RESTORE_CONTAINER" \
  -e POSTGRES_PASSWORD=ci -e POSTGRES_DB=awaken \
  -v "$RECOVERY_MOUNT_ROOT/restore/base:/var/lib/postgresql/data" \
  -v "$RECOVERY_MOUNT_ROOT/restore/wal:/wal-archive:ro" \
  "$POSTGRES_IMAGE" >/dev/null
# Read only after the restore reaches its target and promotes.
if ! wait_for_restore_promotion "$RESTORE_CONTAINER"; then
  docker logs "$RESTORE_CONTAINER" >&2
  echo "restored PostgreSQL did not reach the recovery target and promote" >&2
  exit 1
fi

# Recovery decision table:
# R1 base + target WAL + valid object => both committed rows and exact object;
# R2 post-target WAL => excluded by recovery_target_lsn; R3 corrupt bundle,
# missing object, or mismatched digest => fail before a success claim.
ROWS=$(docker exec "$RESTORE_CONTAINER" psql -U postgres -d awaken -tAc \
  "SELECT string_agg(operation_id, ',' ORDER BY operation_id) FROM reliability_recovery_probe" \
  | tr -d '[:space:]')
expect_equal "R1/R2 restored operations" "at-target,base" "$ROWS"
RESTORED_KEY=$(docker exec "$RESTORE_CONTAINER" psql -U postgres -d awaken -tAc \
  "SELECT object_key FROM reliability_recovery_probe WHERE operation_id = 'at-target'" \
  | tr -d '[:space:]')
RESTORED_SHA256=$(docker exec "$RESTORE_CONTAINER" psql -U postgres -d awaken -tAc \
  "SELECT object_sha256 FROM reliability_recovery_probe WHERE operation_id = 'at-target'" \
  | tr -d '[:space:]')
expect_equal "R1 restored object key" "$CONTENT_KEY" "$RESTORED_KEY"
expect_equal "R1 restored object digest" "$CONTENT_SHA256" "$RESTORED_SHA256"
docker run --rm --network "container:$OBJECT_CONTAINER" \
  -v "$RECOVERY_MOUNT_ROOT:/recovery" --entrypoint /bin/sh "$MC_IMAGE" -ec \
  "mc alias set restored http://127.0.0.1:9000 minioadmin minioadmin >/dev/null
   mc cp restored/awaken-blobs-restored/$CONTENT_KEY /recovery/restored-content.txt >/dev/null"
expect_equal "R3 restored object content" "$RESTORED_SHA256" \
  "$(sha256sum "$RESTORED_CONTENT" | awk '{print $1}')"

echo "✓ PostgreSQL PITR restored the target prefix and exact immutable object"
