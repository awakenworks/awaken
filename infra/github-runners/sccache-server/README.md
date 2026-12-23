# Shared `sccache` Backends (LAN MinIO + Alibaba Cloud OSS + Auto Fallback)

Awaken supports a **three-tier automatic fallback** for `sccache` selected before each build by [`../select_sccache_backend.py`](../select_sccache_backend.py):

1. **LAN MinIO (`lan-minio`)** — Probed within `1s` (`/minio/health/live`) on self-hosted runners. Fastest (`<1ms`, Gigabit LAN) and **zero egress cost**. Automatically skipped on GitHub-hosted runners.
2. **Alibaba Cloud OSS (`aliyun-oss-rw` / `aliyun-oss-ro`)** — Probed within `2s` when LAN MinIO is unreachable (e.g., `96.16` offline, remote host, or GitHub-hosted `macos-intel`). Uses read-only RAM credentials on `pull_request` jobs to prevent cache poisoning, and automatically adds `.aliyuncs.com` to `NO_PROXY`.
3. **Local Disk (`local-disk`)** — When all remote backends are offline or unconfigured, unsets all `SCCACHE_BUCKET`/`SCCACHE_ENDPOINT`/`AWS_*` variables and uses `SCCACHE_DIR` so `sccache` **never stalls on remote timeouts**.

---

## Option A: LAN MinIO Server (Recommended for Self-Hosted Fleet)

Run an S3-compatible MinIO cache on the primary bare-metal Linux heavy host (`192.168.96.16` class) so the native Linux host and overflow WSL2 / macOS / Windows runners can share compiled Rust artifacts over the local network.

### Prerequisites

- Docker Engine + Docker Compose plugin on the host.
- Local MinIO images (`awaken-ci-minio:release-2024-12-18-88182336ab57` and `awaken-ci-mc:release-2024-11-21-0312010a9d0a`), which `scripts/ci/pg_tests.sh` builds from pinned sha256-verified GitHub releases, or override `MINIO_IMAGE` / `MINIO_CLIENT_IMAGE` in `.env`.

### 1. Configure and Start

```bash
cd infra/github-runners/sccache-server
cp .env.example .env
chmod 600 .env
# Edit .env: set strong random MINIO_ROOT_USER / MINIO_ROOT_PASSWORD and
# set SCCACHE_BIND_HOST=192.168.96.16 (or keep 127.0.0.1 for local-only testing).
docker compose up -d
```

> Never commit `.env`. Keep the MinIO API port (`9000`) and console (`9001`) firewalled to trusted private LAN runner IPs only.

Example host firewall rule (UFW on Ubuntu):

```bash
sudo ufw allow from 192.168.96.0/24 to any port 9000 proto tcp comment 'awaken LAN sccache'
```

### 2. Connect Self-Hosted Runners

Add LAN variables to the runner's untracked `<runner-dir>/.env` (mode `0600`, never committed):

```dotenv
AWAKEN_SCCACHE_LAN_ENDPOINT=http://192.168.96.16:9000
AWAKEN_SCCACHE_LAN_BUCKET=awaken-sccache
AWAKEN_SCCACHE_LAN_ACCESS_KEY_ID=<your-local-lan-access-key>
AWAKEN_SCCACHE_LAN_SECRET_ACCESS_KEY=<your-local-lan-secret-key>
```

---

## Option B: Alibaba Cloud OSS via `aliyun` CLI (For GitHub-Hosted & Remote Fallback)

Use [`provision-aliyun-oss.sh`](provision-aliyun-oss.sh) to idempotently create a private OSS bucket, 14-day Lifecycle auto-expiration rule, and least-privilege RW + RO RAM users:

```bash
# Preview every aliyun CLI call first:
./infra/github-runners/sccache-server/provision-aliyun-oss.sh \
  --bucket awaken-sccache-hk \
  --region cn-hongkong \
  --expire-days 14 \
  --dry-run

# Apply (pass --create-keys to mint RAM AccessKeys printed once to stdout):
./infra/github-runners/sccache-server/provision-aliyun-oss.sh \
  --bucket awaken-sccache-hk \
  --region cn-hongkong \
  --expire-days 14 \
  --create-keys
```

> **Cost & latency note**: Choose `cn-hongkong` or `ap-southeast-1` when serving GitHub-hosted runners (`macos-intel`) alongside self-hosted hosts. Keep LAN MinIO as Tier 1 on self-hosted runners to avoid public OSS egress charges on high-frequency local runs.

Then configure GitHub repository variables & secrets (credentials never enter Git):

```bash
gh variable set AWAKEN_SCCACHE_OSS_BUCKET   --body "awaken-sccache-hk"
gh variable set AWAKEN_SCCACHE_OSS_ENDPOINT --body "https://oss-cn-hongkong.aliyuncs.com"
gh variable set AWAKEN_SCCACHE_OSS_REGION   --body "oss-cn-hongkong"

# Protected environment (RW):
gh secret set AWAKEN_SCCACHE_OSS_ACCESS_KEY_ID     --env local-runners
gh secret set AWAKEN_SCCACHE_OSS_SECRET_ACCESS_KEY --env local-runners

# Pull-request cache hits without poisoning (RO):
gh secret set AWAKEN_SCCACHE_OSS_RO_ACCESS_KEY_ID
gh secret set AWAKEN_SCCACHE_OSS_RO_SECRET_ACCESS_KEY
```

---

## Verify Automatic Fallback Locally

```bash
python3 infra/github-runners/select_sccache_backend.py --self-test
python3 infra/github-runners/select_sccache_backend.py --dry-run --format json
sccache --show-stats
```
