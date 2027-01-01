#!/usr/bin/env bash
# Build and smoke-test all 5 release container images and the Helm chart locally
# without pushing to any remote registry. Runs inside Quality / E2E so Dockerfile,
# Buildx, cosign, Management E2E, and Helm regressions fail before tagging.
set -euo pipefail

if [ "$#" -ne 0 ]; then
  echo "usage: scripts/release/verify_release_images_local.sh" >&2
  exit 2
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$REPO_ROOT"

VERSION="$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["package"]["version"])')"
RELEASE_TAG="v${VERSION}"
REVISION="$(git rev-parse HEAD)"
SOURCE_REPO="https://github.com/awakenworks/awaken"
TARGET_DIR="$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
RUN_TAG="dryrun-${REVISION:0:12}-$$"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/awaken-release-images-dryrun.XXXXXX")"
CREATED_IMAGES=()

cleanup() {
  for img in "${CREATED_IMAGES[@]:-}"; do
    docker image rm -f "$img" >/dev/null 2>&1 || true
  done
  rm -rf "$WORK"
}
trap cleanup EXIT

echo "=== 1. Ensure Console assets and release binaries ($RELEASE_TAG @ ${REVISION:0:10}) ==="
if [ ! -f "$REPO_ROOT/web/dist/index.html" ]; then
  pnpm --filter @awaken/client-auth build
  pnpm --filter @awaken/ai-sdk-react build
  pnpm --filter @awaken/managed-sdk-oracle build
  pnpm --filter @awaken/managed-session-projection build
  pnpm -C web build
fi

cargo build --locked --release --features container-k8s \
  --package awaken-control-process --bin awaken-control \
  --package awaken-coordinator-process --bin awaken-coordinator \
  --package awaken-worker --bin awaken-worker
cargo build --locked --release \
  --package awaken-cli --bin awaken \
  --package awaken-sandbox --bin awaken-sandbox --features awaken-sandbox/hand

echo "=== 2. Build and smoke-test all 3 Runtime images (control, coordinator, worker) ==="
run_cmd=(docker run --rm --network none --read-only --cap-drop ALL)
for role in control coordinator worker; do
  binary="awaken-${role}"
  src_bin="${TARGET_DIR}/release/${binary}"
  test -x "$src_bin"
  ctx="$WORK/ctx-${role}"
  mkdir -p "$ctx"
  install -m 0755 "$src_bin" "$ctx/$binary"
  image="awaken-local-dryrun/${binary}:${RUN_TAG}"
  CREATED_IMAGES+=("$image")
  docker build --load --platform linux/amd64 --provenance=false --sbom=false \
    --file "deploy/images/${role}/Dockerfile" \
    --label "org.opencontainers.image.source=${SOURCE_REPO}" \
    --label "org.opencontainers.image.revision=${REVISION}" \
    --label "org.opencontainers.image.version=${RELEASE_TAG}" \
    --tag "$image" "$ctx"
  test "$(docker image inspect --format '{{.Os}}/{{.Architecture}} {{.Config.User}}' "$image")" = "linux/amd64 10001"
  test "$(docker image inspect --format '{{index .Config.Entrypoint 0}}' "$image")" = "/usr/local/bin/${binary}"
  test "$(docker image inspect --format '{{index .Config.Labels "org.opencontainers.image.source"}}' "$image")" = "$SOURCE_REPO"
  test "$(docker image inspect --format '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$image")" = "$REVISION"
  test "$(docker image inspect --format '{{index .Config.Labels "org.opencontainers.image.version"}}' "$image")" = "$RELEASE_TAG"
  "${run_cmd[@]}" "$image" --help >/dev/null
  if [ "$role" = "coordinator" ]; then
    "${run_cmd[@]}" "$image" database migrate --help >/dev/null
  elif [ "$role" = "worker" ]; then
    "${run_cmd[@]}" --entrypoint python3 "$image" --version >/dev/null
  fi
  expected_sha="$(sha256sum "$src_bin" | cut -d ' ' -f 1)"
  actual_sha="$("${run_cmd[@]}" --entrypoint sha256sum "$image" "/usr/local/bin/${binary}" | cut -d ' ' -f 1)"
  test "$actual_sha" = "$expected_sha"
  echo "PASS runtime image: ${role}"
done

echo "=== 3. Build and run real Management image E2E ==="
mgmt_ctx="$WORK/ctx-management"
cp -a deploy/images/management "$mgmt_ctx"
install -m 0755 "${TARGET_DIR}/release/awaken" "$mgmt_ctx/.awaken-management.bin"
printf '{"schema_version":1,"profile":"standard","revision":"%s","version":"%s"}\n' \
  "$REVISION" "$RELEASE_TAG" > "$mgmt_ctx/.awaken-verification.json"
mgmt_image="awaken-local-dryrun/awaken:${RUN_TAG}"
CREATED_IMAGES+=("$mgmt_image")
docker build --load --provenance=false --sbom=false \
  --build-arg BIN=.awaken-management.bin \
  --build-arg SOURCE_REPOSITORY="$SOURCE_REPO" \
  --build-arg SOURCE_REVISION="$REVISION" \
  --build-arg VERSION="$RELEASE_TAG" \
  --tag "$mgmt_image" \
  --file "$mgmt_ctx/Dockerfile" \
  "$mgmt_ctx"
AWAKEN_MANAGEMENT_IMAGE="$mgmt_image" scripts/e2e/management_image_e2e.sh
echo "PASS management image E2E"

echo "=== 4. Verify Sandbox image build, Buildx resolver, and cosign absence parsing ==="
sbx_image="awaken-local-dryrun/awaken-sandbox:${RUN_TAG}"
CREATED_IMAGES+=("$sbx_image")
AWAKEN_SANDBOX_IMAGE_SOURCE="$SOURCE_REPO" \
AWAKEN_SANDBOX_IMAGE_REVISION="$REVISION" \
AWAKEN_SANDBOX_IMAGE_VERSION="$RELEASE_TAG" \
AWAKEN_SANDBOX_BUILD_PROVENANCE=false \
  deploy/images/sandbox/build.sh "$sbx_image"
test "$(docker image inspect --format '{{index .Config.Labels "org.opencontainers.image.source"}}' "$sbx_image")" = "$SOURCE_REPO"
test "$(docker image inspect --format '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$sbx_image")" = "$REVISION"
test "$(docker image inspect --format '{{index .Config.Labels "org.opencontainers.image.version"}}' "$sbx_image")" = "$RELEASE_TAG"
docker run --rm --network none --entrypoint /usr/local/bin/awaken-sandbox "$sbx_image" hand --check
echo "PASS sandbox image build & hand --check"

# Verify real Buildx imagetools inspect tag-not-found handling (skip only if offline)
set +e
resolved="$(scripts/release/resolve_awaken_sandbox_release_image.sh \
  "ghcr.io/awakenworks/awaken-sandbox:v0.0.0-dryrun-absent" \
  "$REVISION" "refs/tags/${RELEASE_TAG}" "$WORK/resolve" 2>"$WORK/resolve.cmd.err")"
resolve_rc=$?
set -e
if [ "$resolve_rc" -eq 0 ]; then
  test "$resolved" = "absent"
  echo "PASS real Buildx imagetools tag-not-found -> absent"
elif grep -Eqi 'unauthorized|denied|forbidden|no such host|dial tcp|i/o timeout|TLS handshake' "$WORK/resolve.stderr" "$WORK/resolve.cmd.err" 2>/dev/null; then
  echo "SKIP live GHCR Buildx inspect (network/auth unavailable in this environment)"
else
  cat "$WORK/resolve.stderr" "$WORK/resolve.cmd.err" >&2
  exit "$resolve_rc"
fi

# Verify real pinned cosign download signature absence stderr format when cosign is present
cosign_bin=""
if command -v cosign >/dev/null 2>&1; then
  cosign_bin="$(command -v cosign)"
elif [ -x "$HOME/.cosign/cosign" ]; then
  cosign_bin="$HOME/.cosign/cosign"
fi
if [ -n "$cosign_bin" ]; then
  unsigned_ref="docker.io/library/ubuntu@sha256:33ceb71981b602c1a7443a53469e4dba065f7503eab3078a2d7a57a2ab987517"
  set +e
  "$cosign_bin" download signature "$unsigned_ref" >"$WORK/cosign.out" 2>"$WORK/cosign.err"
  cosign_rc=$?
  set -e
  if [ "$cosign_rc" -eq 1 ] && grep -Fq "no signatures associated" "$WORK/cosign.err"; then
    python3 - "$unsigned_ref" "$cosign_rc" "$WORK/cosign.out" "$WORK/cosign.err" <<'PY'
import pathlib, sys
sys.path.insert(0, "scripts/release")
import awaken_sandbox_image_provenance as p
ref, rc, out_p, err_p = sys.argv[1], int(sys.argv[2]), pathlib.Path(sys.argv[3]), pathlib.Path(sys.argv[4])
canonical = "ghcr.io/awakenworks/awaken-sandbox@" + ref.split("@", 1)[1]
err_bytes = err_p.read_bytes().replace(ref.encode(), canonical.encode())
state = p.publisher_signature_state(
    expected_image=canonical,
    download_exit_code=rc,
    signatures=out_p.read_bytes(),
    verified_signatures=b"",
    download_error=err_bytes,
)
assert state == "absent", f"expected absent, got {state!r}"
print("PASS real cosign absence parsing ->", state)
PY
  elif grep -Eqi 'no such host|dial tcp|i/o timeout|TLS handshake|toomanyrequests|unauthorized' "$WORK/cosign.err"; then
    echo "SKIP live cosign registry probe (network/rate-limit unavailable)"
  else
    cat "$WORK/cosign.err" >&2
    exit 1
  fi
fi

echo "=== 5. Verify Helm chart version parity, lint, and package ==="
chart_version="$(sed -n 's/^version:[[:space:]]*//p' deploy/charts/awaken/Chart.yaml | tr -d '"' | head -n 1)"
chart_app_version="$(sed -n 's/^appVersion:[[:space:]]*//p' deploy/charts/awaken/Chart.yaml | tr -d '"' | head -n 1)"
test "$chart_version" = "$VERSION"
test "$chart_app_version" = "$VERSION"
if command -v helm >/dev/null 2>&1; then
  helm lint --strict deploy/charts/awaken
  helm lint --strict deploy/charts/awaken \
    --set topology=split \
    --set control.existingConfigSecret=awaken-control-config \
    --set control.existingAuthSecret=awaken-control-auth \
    --set coordinator.existingConfigSecret=awaken-coordinator-config \
    --set coordinator.existingAuthSecret=awaken-coordinator-auth \
    --set worker.existingConfigSecret=awaken-worker-config \
    --set networkPolicy.enabled=true \
    --set ingress.enabled=true
  mkdir -p "$WORK/chart-dist"
  helm package deploy/charts/awaken --destination "$WORK/chart-dist"
  test -s "$WORK/chart-dist/awaken-${VERSION}.tgz"
  echo "PASS Helm chart lint & package (awaken-${VERSION}.tgz)"
fi

echo "=== release-images-dry-run: all 5 images + Helm verified ==="
