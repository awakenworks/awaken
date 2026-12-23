#!/usr/bin/env python3
"""Three-tier sccache backend selector with fast health-probe automatic fallback.

Selection priority (fail-fast, zero compile-time stall when remote storage is offline):
  1. LAN MinIO / S3  (AWAKEN_SCCACHE_LAN_ENDPOINT + AWAKEN_SCCACHE_LAN_BUCKET)
     Skipped on GitHub-hosted runners (--github-hosted or RUNNER_ENVIRONMENT=github-hosted).
  2. Alibaba Cloud OSS (AWAKEN_SCCACHE_OSS_ENDPOINT + AWAKEN_SCCACHE_OSS_BUCKET + credentials)
     Supports read-only fallback credentials for pull_request jobs.
  3. Local Disk Cache (SCCACHE_DIR + SCCACHE_CACHE_SIZE), unsetting remote S3 vars so
     sccache never stalls waiting for unreachable remote endpoints.
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import shlex
import socket
import ssl
import sys
import tempfile
import unittest
import urllib.parse
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Mapping

REMOTE_CLEAR_VARS = (
    "SCCACHE_BUCKET",
    "SCCACHE_ENDPOINT",
    "SCCACHE_REGION",
    "SCCACHE_S3_USE_SSL",
    "SCCACHE_S3_KEY_PREFIX",
    "SCCACHE_S3_NO_CREDENTIALS",
    "SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE",
    "SCCACHE_S3_SERVER_SIDE_ENCRYPTION",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
)


@dataclass(frozen=True)
class SelectionResult:
    tier: str
    reason: str
    env_set: dict[str, str]
    env_unset: tuple[str, ...]
    secret_keys: tuple[str, ...] = ()

    def public_summary(self) -> dict[str, object]:
        redacted_env = {
            k: ("***" if k in self.secret_keys else v)
            for k, v in sorted(self.env_set.items())
        }
        return {
            "tier": self.tier,
            "reason": self.reason,
            "env_set": redacted_env,
            "env_unset": list(self.env_unset),
        }


def default_http_probe(url: str, timeout_seconds: float) -> tuple[bool, str]:
    """Perform a fast, proxy-free HTTP/HTTPS HEAD probe against the target URL."""
    parsed = urllib.parse.urlsplit(url)
    scheme = (parsed.scheme or "").lower()
    host = parsed.hostname
    if scheme not in ("http", "https") or not host:
        return False, f"invalid url: {url}"
    port = parsed.port or (443 if scheme == "https" else 80)
    path = parsed.path or "/"
    if parsed.query:
        path = f"{path}?{parsed.query}"

    conn: http.client.HTTPConnection | None = None
    try:
        if scheme == "https":
            ctx = ssl.create_default_context()
            conn = http.client.HTTPSConnection(host, port, timeout=timeout_seconds, context=ctx)
        else:
            conn = http.client.HTTPConnection(host, port, timeout=timeout_seconds)
        conn.request("HEAD", path, headers={"User-Agent": "awaken-sccache-probe/1"})
        resp = conn.getresponse()
        # Any HTTP response < 500 (including 200/403/404 from OSS root) proves TCP+TLS+HTTP reachability.
        # For MinIO /minio/health/live specifically, require 2xx.
        if path == "/minio/health/live":
            ok = 200 <= resp.status < 300
        else:
            ok = 200 <= resp.status < 500
        return ok, f"HTTP {resp.status}"
    except (OSError, socket.timeout, http.client.HTTPException, ssl.SSLError) as exc:
        return False, f"{type(exc).__name__}: {exc}"
    finally:
        if conn is not None:
            try:
                conn.close()
            except OSError:
                pass


def merge_no_proxy(existing: str, additions: list[str]) -> str:
    items = [entry.strip() for entry in existing.split(",") if entry.strip()]
    seen = {entry.lower() for entry in items}
    for candidate in additions:
        cleaned = candidate.strip()
        if cleaned and cleaned.lower() not in seen:
            items.append(cleaned)
            seen.add(cleaned.lower())
    return ",".join(items)


def _endpoint_host_and_ssl(endpoint: str) -> tuple[str, bool]:
    parsed = urllib.parse.urlsplit(endpoint)
    host = parsed.hostname or ""
    use_ssl = (parsed.scheme or "").lower() == "https"
    return host, use_ssl


def select_backend(
    env: Mapping[str, str],
    *,
    github_hosted: bool = False,
    read_only_only: bool = False,
    lan_timeout: float = 1.0,
    oss_timeout: float = 2.0,
    default_local_dir: str = "",
    default_cache_size: str = "20G",
    enable_rustc_wrapper: bool = False,
    probe: Callable[[str, float], tuple[bool, str]] = default_http_probe,
) -> SelectionResult:
    notes: list[str] = []
    existing_no_proxy = env.get("NO_PROXY") or env.get("no_proxy") or ""

    # Tier 1: LAN MinIO / S3 (self-hosted only)
    lan_endpoint = (env.get("AWAKEN_SCCACHE_LAN_ENDPOINT") or "").strip().rstrip("/")
    lan_bucket = (env.get("AWAKEN_SCCACHE_LAN_BUCKET") or "awaken-sccache").strip()
    lan_ak = (env.get("AWAKEN_SCCACHE_LAN_ACCESS_KEY_ID") or "").strip()
    lan_sk = (env.get("AWAKEN_SCCACHE_LAN_SECRET_ACCESS_KEY") or "").strip()
    lan_region = (env.get("AWAKEN_SCCACHE_LAN_REGION") or "us-east-1").strip()

    if github_hosted:
        notes.append("lan-minio: skipped (github-hosted)")
    elif lan_endpoint and lan_bucket:
        health_url = f"{lan_endpoint}/minio/health/live"
        ok, detail = probe(health_url, lan_timeout)
        if ok:
            host, use_ssl = _endpoint_host_and_ssl(lan_endpoint)
            no_proxy = merge_no_proxy(existing_no_proxy, [host, "127.0.0.1", "localhost"])
            out: dict[str, str] = {
                "AWAKEN_SCCACHE_TIER": "lan-minio",
                "SCCACHE_BUCKET": lan_bucket,
                "SCCACHE_ENDPOINT": lan_endpoint,
                "SCCACHE_REGION": lan_region,
                "SCCACHE_S3_USE_SSL": "true" if use_ssl else "false",
                "NO_PROXY": no_proxy,
                "no_proxy": no_proxy,
            }
            secrets: list[str] = []
            if lan_ak and lan_sk:
                out["AWS_ACCESS_KEY_ID"] = lan_ak
                out["AWS_SECRET_ACCESS_KEY"] = lan_sk
                secrets.extend(["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"])
            if enable_rustc_wrapper:
                out["RUSTC_WRAPPER"] = "sccache"
                out["CARGO_INCREMENTAL"] = "0"
            return SelectionResult(
                tier="lan-minio",
                reason=f"LAN MinIO healthy ({detail})",
                env_set=out,
                env_unset=(
                    "SCCACHE_S3_NO_CREDENTIALS",
                    "SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE",
                    "AWS_SESSION_TOKEN",
                ),
                secret_keys=tuple(secrets),
            )
        notes.append(f"lan-minio: unreachable ({detail})")
    else:
        notes.append("lan-minio: not configured")

    # Tier 2: Alibaba Cloud OSS (S3-compatible)
    oss_endpoint = (env.get("AWAKEN_SCCACHE_OSS_ENDPOINT") or "").strip().rstrip("/")
    oss_bucket = (env.get("AWAKEN_SCCACHE_OSS_BUCKET") or "").strip()
    oss_region = (env.get("AWAKEN_SCCACHE_OSS_REGION") or "").strip()
    oss_prefix = (env.get("AWAKEN_SCCACHE_OSS_KEY_PREFIX") or "").strip()

    if read_only_only:
        oss_ak = (env.get("AWAKEN_SCCACHE_OSS_RO_ACCESS_KEY_ID") or "").strip()
        oss_sk = (env.get("AWAKEN_SCCACHE_OSS_RO_SECRET_ACCESS_KEY") or "").strip()
        cred_mode = "ro"
    else:
        rw_ak = (env.get("AWAKEN_SCCACHE_OSS_ACCESS_KEY_ID") or "").strip()
        rw_sk = (env.get("AWAKEN_SCCACHE_OSS_SECRET_ACCESS_KEY") or "").strip()
        ro_ak = (env.get("AWAKEN_SCCACHE_OSS_RO_ACCESS_KEY_ID") or "").strip()
        ro_sk = (env.get("AWAKEN_SCCACHE_OSS_RO_SECRET_ACCESS_KEY") or "").strip()
        if rw_ak and rw_sk:
            oss_ak, oss_sk, cred_mode = rw_ak, rw_sk, "rw"
        elif ro_ak and ro_sk:
            oss_ak, oss_sk, cred_mode = ro_ak, ro_sk, "ro"
        else:
            oss_ak, oss_sk, cred_mode = "", "", "rw/ro"

    if oss_endpoint and oss_bucket and oss_ak and oss_sk:
        ok, detail = probe(oss_endpoint, oss_timeout)
        if ok:
            host, use_ssl = _endpoint_host_and_ssl(oss_endpoint)
            if not oss_region and host.startswith("oss-") and ".aliyuncs.com" in host:
                oss_region = host.split(".")[0]
            no_proxy = merge_no_proxy(existing_no_proxy, [host, ".aliyuncs.com"])
            out = {
                "AWAKEN_SCCACHE_TIER": f"aliyun-oss-{cred_mode}",
                "SCCACHE_BUCKET": oss_bucket,
                "SCCACHE_ENDPOINT": oss_endpoint,
                "SCCACHE_REGION": oss_region or "oss-cn-hongkong",
                "SCCACHE_S3_USE_SSL": "true" if use_ssl else "false",
                # Alibaba Cloud OSS rejects S3 path-style requests with SecondLevelDomainForbidden.
                "SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE": "true",
                "AWS_ACCESS_KEY_ID": oss_ak,
                "AWS_SECRET_ACCESS_KEY": oss_sk,
                "NO_PROXY": no_proxy,
                "no_proxy": no_proxy,
            }
            if oss_prefix:
                out["SCCACHE_S3_KEY_PREFIX"] = oss_prefix
            if enable_rustc_wrapper:
                out["RUSTC_WRAPPER"] = "sccache"
                out["CARGO_INCREMENTAL"] = "0"
            return SelectionResult(
                tier=f"aliyun-oss-{cred_mode}",
                reason=f"Alibaba Cloud OSS reachable ({detail}, mode={cred_mode}; {'; '.join(notes)})",
                env_set=out,
                env_unset=(
                    "SCCACHE_S3_NO_CREDENTIALS",
                    "AWS_SESSION_TOKEN",
                ),
                secret_keys=("AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"),
            )
        notes.append(f"aliyun-oss: unreachable ({detail})")
    elif oss_endpoint or oss_bucket:
        notes.append(f"aliyun-oss: skipped (missing {cred_mode} credentials)")
    else:
        notes.append("aliyun-oss: not configured")

    # Tier 3: Local Disk Cache (always safe, zero remote timeout stall)
    local_dir = (
        env.get("SCCACHE_DIR")
        or default_local_dir
        or str(Path.home() / ".cache" / "sccache")
    )
    cache_size = (env.get("SCCACHE_CACHE_SIZE") or default_cache_size).strip()
    out = {
        "AWAKEN_SCCACHE_TIER": "local-disk",
        "SCCACHE_DIR": local_dir,
        "SCCACHE_CACHE_SIZE": cache_size,
    }
    if enable_rustc_wrapper:
        out["RUSTC_WRAPPER"] = "sccache"
        out["CARGO_INCREMENTAL"] = "0"
    return SelectionResult(
        tier="local-disk",
        reason=f"Fallback to local disk cache ({'; '.join(notes)})",
        env_set=out,
        env_unset=REMOTE_CLEAR_VARS,
    )


def write_github_env(
    result: SelectionResult,
    github_env_path: Path,
    current_env: Mapping[str, str] | None = None,
) -> None:
    # Mask any secret values before writing to GITHUB_ENV.
    for key in result.secret_keys:
        value = result.env_set.get(key, "")
        if value:
            print(f"::add-mask::{value}", flush=True)

    active_env = os.environ if current_env is None else current_env
    lines: list[str] = []
    # GitHub Actions GITHUB_ENV cannot truly `unset` a variable; writing `KEY=`
    # exports an empty string, which breaks sccache's strict boolean parsers
    # (e.g. SCCACHE_S3_NO_CREDENTIALS="", SCCACHE_S3_USE_SSL=""). Only override
    # variables that are actually set in the current environment, and reset
    # boolean flags to "false" instead of "".
    bool_clear_keys = {
        "SCCACHE_S3_NO_CREDENTIALS",
        "SCCACHE_S3_USE_SSL",
        "SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE",
    }
    for key in result.env_unset:
        if not active_env.get(key):
            continue
        if key in bool_clear_keys:
            lines.append(f"{key}=false")
        else:
            lines.append(f"{key}=")
    for key, value in sorted(result.env_set.items()):
        if "\n" in value or "\r" in value:
            raise ValueError(f"refusing multiline env value for {key}")
        lines.append(f"{key}={value}")
    with github_env_path.open("a", encoding="utf-8", newline="\n") as handle:
        handle.write("\n".join(lines) + "\n")


def format_shell_exports(result: SelectionResult) -> str:
    lines: list[str] = []
    if result.env_unset:
        lines.append("unset " + " ".join(shlex.quote(k) for k in result.env_unset))
    for key, value in sorted(result.env_set.items()):
        lines.append(f"export {key}={shlex.quote(value)}")
    return "\n".join(lines)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Select sccache backend with 3-tier automatic fallback (LAN MinIO -> Alibaba Cloud OSS -> local disk).",
        allow_abbrev=False,
    )
    parser.add_argument("--github-hosted", action="store_true", help="Skip LAN MinIO tier (for GitHub-hosted runners).")
    parser.add_argument("--read-only", action="store_true", help="Use read-only OSS credentials only (for untrusted/PR builds).")
    parser.add_argument("--lan-timeout", type=float, default=1.0, help="LAN MinIO health probe timeout in seconds (default: 1.0).")
    parser.add_argument("--oss-timeout", type=float, default=2.0, help="Alibaba Cloud OSS probe timeout in seconds (default: 2.0).")
    parser.add_argument("--local-dir", default="", help="Fallback local SCCACHE_DIR path.")
    parser.add_argument("--cache-size", default="20G", help="Fallback local SCCACHE_CACHE_SIZE (default: 20G).")
    parser.add_argument("--enable-rustc-wrapper", action="store_true", help="Also export RUSTC_WRAPPER=sccache and CARGO_INCREMENTAL=0.")
    parser.add_argument("--github-env", default="", help="Append selected exports to a GitHub Actions GITHUB_ENV file.")
    parser.add_argument("--format", choices=("summary", "json", "shell"), default="summary", help="Output format (default: summary).")
    parser.add_argument("--dry-run", action="store_true", help="Do not write --github-env.")
    parser.add_argument("--self-test", action="store_true", help="Run built-in offline unit tests.")
    return parser


class _SelfTests(unittest.TestCase):
    def test_lan_preferred_when_healthy(self) -> None:
        env = {
            "AWAKEN_SCCACHE_LAN_ENDPOINT": "http://192.168.96.16:9000",
            "AWAKEN_SCCACHE_LAN_BUCKET": "awaken-sccache",
            "AWAKEN_SCCACHE_OSS_ENDPOINT": "https://oss-cn-hongkong.aliyuncs.com",
            "AWAKEN_SCCACHE_OSS_BUCKET": "awaken-oss",
            "AWAKEN_SCCACHE_OSS_ACCESS_KEY_ID": "ak-demo",
            "AWAKEN_SCCACHE_OSS_SECRET_ACCESS_KEY": "sk-demo",
        }
        res = select_backend(env, probe=lambda url, _t: (True, "HTTP 200"))
        self.assertEqual(res.tier, "lan-minio")
        self.assertEqual(res.env_set["SCCACHE_ENDPOINT"], "http://192.168.96.16:9000")
        self.assertEqual(res.env_set["SCCACHE_S3_USE_SSL"], "false")
        self.assertNotIn("SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE", res.env_set)
        self.assertIn("SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE", res.env_unset)
        self.assertIn("192.168.96.16", res.env_set["NO_PROXY"])

    def test_lan_unreachable_falls_back_to_aliyun_oss(self) -> None:
        env = {
            "AWAKEN_SCCACHE_LAN_ENDPOINT": "http://192.168.96.16:9000",
            "AWAKEN_SCCACHE_OSS_ENDPOINT": "https://oss-cn-hongkong.aliyuncs.com",
            "AWAKEN_SCCACHE_OSS_BUCKET": "awaken-oss",
            "AWAKEN_SCCACHE_OSS_ACCESS_KEY_ID": "ak-rw",
            "AWAKEN_SCCACHE_OSS_SECRET_ACCESS_KEY": "sk-rw",
        }
        def fake_probe(url: str, _t: float) -> tuple[bool, str]:
            if "192.168.96.16" in url:
                return False, "TimeoutError: timed out"
            return True, "HTTP 403"

        res = select_backend(env, probe=fake_probe)
        self.assertEqual(res.tier, "aliyun-oss-rw")
        self.assertEqual(res.env_set["SCCACHE_BUCKET"], "awaken-oss")
        self.assertEqual(res.env_set["SCCACHE_REGION"], "oss-cn-hongkong")
        self.assertEqual(res.env_set["SCCACHE_S3_USE_SSL"], "true")
        self.assertEqual(res.env_set["SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE"], "true")
        self.assertNotIn("SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE", res.env_unset)
        self.assertIn(".aliyuncs.com", res.env_set["NO_PROXY"])
        self.assertEqual(res.public_summary()["env_set"]["AWS_SECRET_ACCESS_KEY"], "***")

    def test_github_hosted_skips_lan_and_uses_ro_on_pr(self) -> None:
        called: list[str] = []
        def fake_probe(url: str, _t: float) -> tuple[bool, str]:
            called.append(url)
            return True, "HTTP 403"

        env = {
            "AWAKEN_SCCACHE_LAN_ENDPOINT": "http://192.168.96.16:9000",
            "AWAKEN_SCCACHE_OSS_ENDPOINT": "https://oss-cn-hongkong.aliyuncs.com",
            "AWAKEN_SCCACHE_OSS_BUCKET": "awaken-oss",
            "AWAKEN_SCCACHE_OSS_ACCESS_KEY_ID": "ak-rw",
            "AWAKEN_SCCACHE_OSS_SECRET_ACCESS_KEY": "sk-rw",
            "AWAKEN_SCCACHE_OSS_RO_ACCESS_KEY_ID": "ak-ro",
            "AWAKEN_SCCACHE_OSS_RO_SECRET_ACCESS_KEY": "sk-ro",
        }
        res = select_backend(env, github_hosted=True, read_only_only=True, probe=fake_probe)
        self.assertEqual(res.tier, "aliyun-oss-ro")
        self.assertEqual(res.env_set["AWS_ACCESS_KEY_ID"], "ak-ro")
        self.assertEqual(res.env_set["SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE"], "true")
        self.assertNotIn("SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE", res.env_unset)
        self.assertEqual(called, ["https://oss-cn-hongkong.aliyuncs.com"])

    def test_all_remote_offline_falls_back_to_local_and_clears_s3(self) -> None:
        env = {
            "AWAKEN_SCCACHE_LAN_ENDPOINT": "http://192.168.96.16:9000",
            "AWAKEN_SCCACHE_OSS_ENDPOINT": "https://oss-cn-hongkong.aliyuncs.com",
            "AWAKEN_SCCACHE_OSS_BUCKET": "awaken-oss",
            "AWAKEN_SCCACHE_OSS_ACCESS_KEY_ID": "ak-rw",
            "AWAKEN_SCCACHE_OSS_SECRET_ACCESS_KEY": "sk-rw",
        }
        res = select_backend(
            env,
            default_local_dir="/tmp/sccache-local",
            probe=lambda _u, _t: (False, "ConnectionRefusedError"),
        )
        self.assertEqual(res.tier, "local-disk")
        self.assertEqual(res.env_set["SCCACHE_DIR"], "/tmp/sccache-local")
        self.assertIn("SCCACHE_BUCKET", res.env_unset)
        self.assertIn("SCCACHE_ENDPOINT", res.env_unset)
        self.assertIn("AWS_SECRET_ACCESS_KEY", res.env_unset)
        self.assertNotIn("SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE", res.env_set)
        self.assertIn("SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE", res.env_unset)

    def test_missing_oss_credentials_falls_back_to_local(self) -> None:
        env = {
            "AWAKEN_SCCACHE_OSS_ENDPOINT": "https://oss-cn-hongkong.aliyuncs.com",
            "AWAKEN_SCCACHE_OSS_BUCKET": "awaken-oss",
        }
        res = select_backend(env, github_hosted=True, probe=lambda _u, _t: (True, "HTTP 200"))
        self.assertEqual(res.tier, "local-disk")
        self.assertIn("missing rw/ro credentials", res.reason)

    def test_github_env_writer_clears_and_writes(self) -> None:
        res = select_backend({}, default_local_dir="/tmp/sc")
        with tempfile.TemporaryDirectory() as tmp:
            gh_env = Path(tmp) / "gh.env"
            # When no remote vars are set, never write empty boolean flags like SCCACHE_S3_NO_CREDENTIALS=
            write_github_env(res, gh_env, current_env={})
            content = gh_env.read_text(encoding="utf-8")
            self.assertNotIn("SCCACHE_S3_NO_CREDENTIALS=", content)
            self.assertNotIn("SCCACHE_BUCKET=", content)
            self.assertIn("SCCACHE_DIR=/tmp/sc\n", content)

            # When remote vars WERE set in parent env, clear strings to "" and booleans to "false"
            gh_env2 = Path(tmp) / "gh2.env"
            write_github_env(
                res,
                gh_env2,
                current_env={
                    "SCCACHE_BUCKET": "stale",
                    "SCCACHE_S3_NO_CREDENTIALS": "true",
                    "SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE": "true",
                },
            )
            content2 = gh_env2.read_text(encoding="utf-8")
            self.assertIn("SCCACHE_BUCKET=\n", content2)
            self.assertIn("SCCACHE_S3_NO_CREDENTIALS=false\n", content2)
            self.assertIn("SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE=false\n", content2)

            # When Alibaba Cloud OSS is selected, virtual-host style is set to "true" without a conflicting clear line.
            oss_res = select_backend(
                {
                    "AWAKEN_SCCACHE_OSS_ENDPOINT": "https://oss-cn-hongkong.aliyuncs.com",
                    "AWAKEN_SCCACHE_OSS_BUCKET": "awaken-oss",
                    "AWAKEN_SCCACHE_OSS_ACCESS_KEY_ID": "ak-rw",
                    "AWAKEN_SCCACHE_OSS_SECRET_ACCESS_KEY": "sk-rw",
                },
                github_hosted=True,
                probe=lambda _u, _t: (True, "HTTP 403"),
            )
            gh_env3 = Path(tmp) / "gh3.env"
            write_github_env(
                oss_res,
                gh_env3,
                current_env={"SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE": "true"},
            )
            content3 = gh_env3.read_text(encoding="utf-8")
            self.assertIn("SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE=true\n", content3)
            self.assertNotIn("SCCACHE_S3_ENABLE_VIRTUAL_HOST_STYLE=false\n", content3)


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(_SelfTests)
        runner = unittest.TextTestRunner(verbosity=2)
        return 0 if runner.run(suite).wasSuccessful() else 1

    is_gh_hosted = args.github_hosted or (os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted")
    result = select_backend(
        os.environ,
        github_hosted=is_gh_hosted,
        read_only_only=args.read_only,
        lan_timeout=args.lan_timeout,
        oss_timeout=args.oss_timeout,
        default_local_dir=args.local_dir,
        default_cache_size=args.cache_size,
        enable_rustc_wrapper=args.enable_rustc_wrapper,
    )

    if args.github_env and not args.dry_run:
        write_github_env(result, Path(args.github_env))

    if args.format == "json":
        print(json.dumps(result.public_summary(), indent=2, sort_keys=True))
    elif args.format == "shell":
        print(format_shell_exports(result))
    else:
        print(f"sccache-backend: selected={result.tier} ({result.reason})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
